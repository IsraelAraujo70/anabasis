//! Reproduction YAML and `formal:` specification schema, loader, and validator.
//!
//! All field names are English-only with `#[serde(deny_unknown_fields)]`.
//! See `docs/v2-contract.md` (Sections 4 and 5) for the full contract.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::LazyLock;

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::chaos::{
    self, ChaosCallback, ChaosFault, ChaosProviderConfig, MAX_CHAOS_DELAY_MS, MAX_DUPLICATE_TIMES,
    MIN_DUPLICATE_TIMES,
};
use crate::config::ProjectConfig;
use crate::env_guard::{self, EnvOrigin};
use crate::json_match;

pub const MAX_CONCURRENT_REQUESTS: usize = 10;
pub const MAX_BODY_TEXT_BYTES: usize = 64 * 1024;
pub const MAX_BASE64_DECODED_BYTES: usize = 1024 * 1024;
pub const MAX_REGEX_LEN: usize = 200;
pub const MAX_SLEEP_S: u64 = 70;
pub const MAX_WAIT_TIMEOUT_S: u64 = 1200;
pub const MAX_REDIS_DELETE_KEYS: usize = 20;
pub const MAX_HMAC_MESSAGE_BYTES: usize = 64 * 1024;
pub const MAX_FORMAL_HIDDEN: u32 = 64;
pub const MAX_FORMAL_LIMIT: usize = 1_000_000;
pub const DEFAULT_EXEC_TIMEOUT_S: u64 = 180;
pub const MAX_EXEC_TIMEOUT_S: u64 = 1_800;
pub const DEFAULT_EXEC_PROBE_TIMEOUT_S: u64 = 30;
pub const MAX_EXEC_PROBE_TIMEOUT_S: u64 = 300;

pub use crate::env_guard::ORIGIN_IP_HEADERS;

static VAR_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").unwrap());
static PROVIDER_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9-]{0,63}$").unwrap());
static HEADER_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9-]{0,63}$").unwrap());
static QUEUE_NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9-]{1,64}$").unwrap());
static TAG_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9_-]{0,63}$").unwrap());

/// Returns `true` when `tag` matches `^[a-z0-9][a-z0-9_-]{0,63}$`.
pub fn is_valid_tag(tag: &str) -> bool {
    TAG_NAME.is_match(tag)
}

/// Root reproduction specification loaded from a `*.yaml` file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ReproductionSpec {
    pub id: String,
    pub title: String,
    pub source: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub requires: Requires,
    #[serde(default)]
    pub formal: Option<FormalSpec>,
    pub steps: Vec<Step>,
}

/// Pre-run setup and environment requirements.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Requires {
    #[serde(default)]
    pub services: Vec<String>,
    #[serde(default)]
    pub flags: BTreeMap<String, String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub providers: Vec<FakeProvider>,
    #[serde(default)]
    pub chaos_providers: Vec<ChaosProviderConfig>,
    #[serde(default)]
    pub redis: Vec<RedisSeed>,
    #[serde(default)]
    pub fixtures: Vec<SqlFixture>,
    #[serde(default)]
    pub forge_origin_ip: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FakeProvider {
    pub name: String,
    pub script: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub env_var: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RedisSeed {
    pub key: String,
    pub value: serde_json::Value,
    #[serde(default)]
    pub ttl_s: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SqlFixture {
    pub name: String,
    pub sql: String,
}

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
    /// Maps to `everystate::conform::ConformOptions.hidden`.
    #[serde(default)]
    pub hidden: Option<u32>,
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

fn default_get_method() -> HttpMethod {
    HttpMethod::Get
}

fn default_true_spec() -> bool {
    true
}

fn default_empty_object() -> serde_json::Value {
    serde_json::Value::Object(serde_json::Map::new())
}

fn default_exec_probe_timeout_s() -> u64 {
    DEFAULT_EXEC_PROBE_TIMEOUT_S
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

// -----------------------------------------------------------------------------
// Steps
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Setup precondition: mismatch yields `Inconclusive`.
    Setup,
    /// Verified behavior: mismatch yields `Fail`.
    #[default]
    Proof,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "UPPERCASE")]
pub enum HttpMethod {
    Get,
    Post,
    Put,
    Patch,
    Delete,
    Options,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Step {
    Http(HttpStep),
    HttpConcurrent(HttpConcurrentStep),
    Sql(SqlStep),
    SqlWrite(SqlWriteStep),
    Redis(RedisStep),
    RedisWrite(RedisWriteStep),
    Compute(ComputeStep),
    Log(LogStep),
    Sleep(SleepStep),
    WaitUntil(WaitUntilStep),
    Exec(ExecStep),
    Dynamodb(DynamodbStep),
    Sqs(SqsStep),
    Chaos(ChaosStep),
    Clock(ClockStep),
}

impl Step {
    pub fn name(&self) -> &str {
        match self {
            Step::Http(s) => &s.name,
            Step::HttpConcurrent(s) => &s.name,
            Step::Sql(s) => &s.name,
            Step::SqlWrite(s) => &s.name,
            Step::Redis(s) => &s.name,
            Step::RedisWrite(s) => &s.name,
            Step::Compute(s) => &s.name,
            Step::Log(s) => &s.name,
            Step::Sleep(s) => &s.name,
            Step::WaitUntil(s) => &s.name,
            Step::Exec(s) => &s.name,
            Step::Dynamodb(s) => &s.name,
            Step::Sqs(s) => &s.name,
            Step::Chaos(s) => &s.name,
            Step::Clock(s) => &s.name,
        }
    }

    pub fn role(&self) -> Role {
        match self {
            Step::Http(s) => s.role,
            Step::HttpConcurrent(s) => s.role,
            Step::Sql(s) => s.role,
            Step::SqlWrite(s) => s.role,
            Step::Redis(s) => s.role,
            Step::RedisWrite(s) => s.role,
            Step::Compute(_) => Role::Setup,
            Step::Log(s) => s.role,
            Step::Sleep(_) => Role::Setup,
            Step::WaitUntil(s) => s.role,
            Step::Exec(s) => s.role,
            Step::Dynamodb(s) => s.role,
            Step::Sqs(s) => s.role,
            Step::Chaos(s) => s.effective_role(),
            Step::Clock(s) => s.role,
        }
    }

    pub fn observe(&self) -> Option<&ObserveSpec> {
        match self {
            Step::Http(s) => s.observe.as_ref(),
            Step::HttpConcurrent(s) => s.observe.as_ref(),
            Step::Sql(s) => s.observe.as_ref(),
            Step::SqlWrite(s) => s.observe.as_ref(),
            Step::Redis(s) => s.observe.as_ref(),
            Step::RedisWrite(s) => s.observe.as_ref(),
            Step::Log(s) => s.observe.as_ref(),
            Step::WaitUntil(s) => s.observe.as_ref(),
            Step::Exec(s) => s.observe.as_ref(),
            Step::Dynamodb(s) => s.observe.as_ref(),
            Step::Sqs(s) => s.observe.as_ref(),
            Step::Chaos(s) => s.observe.as_ref(),
            Step::Clock(s) => s.observe.as_ref(),
            Step::Compute(_) | Step::Sleep(_) => None,
        }
    }

    pub fn observe_mut(&mut self) -> Option<&mut ObserveSpec> {
        match self {
            Step::Http(s) => s.observe.as_mut(),
            Step::HttpConcurrent(s) => s.observe.as_mut(),
            Step::Sql(s) => s.observe.as_mut(),
            Step::SqlWrite(s) => s.observe.as_mut(),
            Step::Redis(s) => s.observe.as_mut(),
            Step::RedisWrite(s) => s.observe.as_mut(),
            Step::Log(s) => s.observe.as_mut(),
            Step::WaitUntil(s) => s.observe.as_mut(),
            Step::Exec(s) => s.observe.as_mut(),
            Step::Dynamodb(s) => s.observe.as_mut(),
            Step::Sqs(s) => s.observe.as_mut(),
            Step::Chaos(s) => s.observe.as_mut(),
            Step::Clock(s) => s.observe.as_mut(),
            Step::Compute(_) | Step::Sleep(_) => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HttpStep {
    pub name: String,
    #[serde(default)]
    pub role: Role,
    #[serde(default)]
    pub service: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    pub method: HttpMethod,
    pub path: String,
    #[serde(default)]
    pub persona: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub body: Option<serde_json::Value>,
    #[serde(default)]
    pub body_text: Option<String>,
    #[serde(default)]
    pub multipart: Option<Vec<MultipartPart>>,
    #[serde(default)]
    pub basic: Option<BasicAuth>,
    pub expect: HttpExpect,
    #[serde(default)]
    pub save: BTreeMap<String, SaveSpec>,
    #[serde(default)]
    pub observe: Option<ObserveSpec>,
}

impl HttpStep {
    pub fn as_request(&self) -> HttpRequest {
        HttpRequest {
            service: self.service.clone(),
            provider: self.provider.clone(),
            method: self.method,
            path: self.path.clone(),
            persona: self.persona.clone(),
            headers: self.headers.clone(),
            body: self.body.clone(),
            body_text: self.body_text.clone(),
            multipart: self.multipart.clone(),
            basic: self.basic.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HttpRequest {
    #[serde(default)]
    pub service: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    pub method: HttpMethod,
    pub path: String,
    #[serde(default)]
    pub persona: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub body: Option<serde_json::Value>,
    #[serde(default)]
    pub body_text: Option<String>,
    #[serde(default)]
    pub multipart: Option<Vec<MultipartPart>>,
    #[serde(default)]
    pub basic: Option<BasicAuth>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct BasicAuth {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MultipartPart {
    pub field: String,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub content_base64: Option<String>,
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub content_type: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum StatusExpect {
    Single(u16),
    OneOf(StatusOneOf),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct StatusOneOf {
    pub one_of: Vec<u16>,
}

impl StatusExpect {
    pub fn accepts(&self, status: u16) -> bool {
        match self {
            StatusExpect::Single(s) => *s == status,
            StatusExpect::OneOf(list) => list.one_of.contains(&status),
        }
    }

    fn validate(&self) -> Result<()> {
        let statuses: &[u16] = match self {
            StatusExpect::Single(s) => std::slice::from_ref(s),
            StatusExpect::OneOf(l) => &l.one_of,
        };
        if statuses.is_empty() || statuses.iter().any(|s| !(100..=599).contains(s)) {
            bail!("status must be 100..=599 (and one_of must be non-empty)");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HttpExpect {
    pub status: StatusExpect,
    #[serde(default)]
    pub headers: Vec<Condition>,
    #[serde(default)]
    pub raw: Option<RawExpect>,
    #[serde(default)]
    pub body: Vec<Condition>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RawExpect {
    #[serde(default)]
    pub min_bytes: Option<u64>,
    #[serde(default)]
    pub starts_with: Option<String>,
    #[serde(default)]
    pub integrity: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HttpConcurrentStep {
    pub name: String,
    #[serde(default)]
    pub role: Role,
    pub requests: Vec<HttpRequest>,
    pub expect: HttpConcurrentExpect,
    #[serde(default)]
    pub observe: Option<ObserveSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HttpConcurrentExpect {
    pub status: StatusExpect,
    #[serde(default, deserialize_with = "deserialize_status_counts")]
    pub counts: BTreeMap<u16, usize>,
    #[serde(default)]
    pub body: Vec<Condition>,
    #[serde(default)]
    pub responses: Vec<ResponseGroup>,
}

struct StatusCodeKey(u16);

impl<'de> Deserialize<'de> for StatusCodeKey {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct StatusCodeVisitor;

        impl serde::de::Visitor<'_> for StatusCodeVisitor {
            type Value = StatusCodeKey;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an HTTP status code integer or numeric string in 100..=599")
            }

            fn visit_u64<E: serde::de::Error>(self, v: u64) -> std::result::Result<Self::Value, E> {
                let code = u16::try_from(v)
                    .map_err(|_| E::custom(format!("status code {v} must be in 100..=599")))?;
                if !(100..=599).contains(&code) {
                    return Err(E::custom(format!(
                        "status code {code} must be in 100..=599"
                    )));
                }
                Ok(StatusCodeKey(code))
            }

            fn visit_i64<E: serde::de::Error>(self, v: i64) -> std::result::Result<Self::Value, E> {
                let code = u16::try_from(v)
                    .map_err(|_| E::custom(format!("status code {v} must be in 100..=599")))?;
                if !(100..=599).contains(&code) {
                    return Err(E::custom(format!(
                        "status code {code} must be in 100..=599"
                    )));
                }
                Ok(StatusCodeKey(code))
            }

            fn visit_str<E: serde::de::Error>(
                self,
                s: &str,
            ) -> std::result::Result<Self::Value, E> {
                if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(E::custom(format!(
                        "status code key '{s}' must be an integer or numeric string in 100..=599"
                    )));
                }
                let code = s.parse::<u16>().map_err(|_| {
                    E::custom(format!("status code key '{s}' must be in 100..=599"))
                })?;
                if !(100..=599).contains(&code) {
                    return Err(E::custom(format!(
                        "status code key '{s}' must be in 100..=599"
                    )));
                }
                Ok(StatusCodeKey(code))
            }
        }

        deserializer.deserialize_any(StatusCodeVisitor)
    }
}

fn deserialize_status_counts<'de, D>(
    deserializer: D,
) -> std::result::Result<BTreeMap<u16, usize>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct StatusCountsVisitor;

    impl<'de> serde::de::Visitor<'de> for StatusCountsVisitor {
        type Value = BTreeMap<u16, usize>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(
                "a map from HTTP status code (integer or numeric string 100..=599) to count",
            )
        }

        fn visit_map<A>(self, mut access: A) -> std::result::Result<Self::Value, A::Error>
        where
            A: serde::de::MapAccess<'de>,
        {
            let mut map = BTreeMap::new();
            while let Some((StatusCodeKey(code), count)) =
                access.next_entry::<StatusCodeKey, usize>()?
            {
                if map.insert(code, count).is_some() {
                    return Err(serde::de::Error::custom(format!(
                        "duplicate status code '{code}' in expect.counts"
                    )));
                }
            }
            Ok(map)
        }
    }

    deserializer.deserialize_map(StatusCountsVisitor)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ResponseGroup {
    #[serde(default)]
    pub status: Option<StatusExpect>,
    pub body: Vec<Condition>,
    pub count: usize,
    #[serde(default)]
    pub save: BTreeMap<String, SaveSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SqlStep {
    pub name: String,
    #[serde(default)]
    pub role: Role,
    pub query: String,
    #[serde(default)]
    pub expect: Vec<Condition>,
    #[serde(default)]
    pub save: BTreeMap<String, SaveSpec>,
    #[serde(default)]
    pub observe: Option<ObserveSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SqlWriteStep {
    pub name: String,
    #[serde(default)]
    pub role: Role,
    pub statement: String,
    #[serde(default)]
    pub rows: Option<u64>,
    #[serde(default)]
    pub observe: Option<ObserveSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RedisStep {
    pub name: String,
    #[serde(default)]
    pub role: Role,
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub keys: Option<String>,
    #[serde(default)]
    pub queue: Option<String>,
    #[serde(default)]
    pub filter: Vec<Condition>,
    #[serde(default)]
    pub expect: Vec<Condition>,
    #[serde(default)]
    pub save: BTreeMap<String, SaveSpec>,
    #[serde(default)]
    pub observe: Option<ObserveSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RedisWriteStep {
    pub name: String,
    #[serde(default)]
    pub role: Role,
    #[serde(default)]
    pub delete: Option<Vec<String>>,
    #[serde(default)]
    pub delete_pattern: Option<String>,
    #[serde(default)]
    pub set: Option<RedisSet>,
    #[serde(default)]
    pub hset: Option<RedisHset>,
    #[serde(default)]
    pub deleted: Option<u64>,
    #[serde(default)]
    pub observe: Option<ObserveSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RedisSet {
    pub key: String,
    pub value: serde_json::Value,
    #[serde(default)]
    pub ttl_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RedisHset {
    pub key: String,
    pub field: String,
    pub value: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ComputeStep {
    pub name: String,
    #[serde(default)]
    pub hmac: Option<HmacSpec>,
    #[serde(default)]
    pub totp: Option<TotpSpec>,
    #[serde(default)]
    pub basic: Option<BasicAuth>,
    pub save: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HmacSpec {
    pub algorithm: HmacAlgorithm,
    pub secret: String,
    pub message: String,
    #[serde(default)]
    pub format: BytesFormat,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum HmacAlgorithm {
    Sha1,
    Sha256,
    Sha512,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum BytesFormat {
    #[default]
    Hex,
    Base64,
    Base64url,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TotpSpec {
    pub secret: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LogStep {
    pub name: String,
    #[serde(default)]
    pub role: Role,
    pub service: String,
    #[serde(default)]
    pub contains: Option<String>,
    #[serde(default)]
    pub not_contains: Option<String>,
    #[serde(default)]
    pub observe: Option<ObserveSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SleepStep {
    pub name: String,
    pub seconds: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct WaitUntilStep {
    pub name: String,
    #[serde(default)]
    pub role: Role,
    pub timeout_s: u64,
    #[serde(default = "default_wait_interval_s")]
    pub interval_s: u64,
    pub step: Box<Step>,
    #[serde(default)]
    pub observe: Option<ObserveSpec>,
}

fn default_wait_interval_s() -> u64 {
    10
}

/// Source for structured JSON parsed by a `type: exec` step.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ExecJsonSource {
    #[default]
    None,
    Stdout,
    File(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ExecExpect {
    #[serde(default = "default_exec_exit_code")]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub stdout_contains: Vec<String>,
    #[serde(default)]
    pub stdout_not_contains: Vec<String>,
    #[serde(default)]
    pub json: Vec<Condition>,
}

impl Default for ExecExpect {
    fn default() -> Self {
        Self {
            exit_code: default_exec_exit_code(),
            stdout_contains: Vec::new(),
            stdout_not_contains: Vec::new(),
            json: Vec::new(),
        }
    }
}

fn default_exec_exit_code() -> Option<i32> {
    Some(0)
}

fn default_exec_timeout_s() -> u64 {
    DEFAULT_EXEC_TIMEOUT_S
}

pub fn default_exec_inherit_env() -> Vec<String> {
    vec![
        "PATH".to_string(),
        "HOME".to_string(),
        "TMPDIR".to_string(),
        "USER".to_string(),
    ]
}

/// Local command execution step with cleared environment, dead-proxy enforcement,
/// timeout, and optional JSON report parsing.
///
/// When `args` is non-empty, executes `Command::new(command).args(args)` directly
/// without a shell. When `args` is empty, executes `command` via `sh -c` on Unix
/// or `cmd /C` on Windows.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ExecStep {
    pub name: String,
    #[serde(default)]
    pub role: Role,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default = "default_exec_inherit_env")]
    pub inherit_env: Vec<String>,
    #[serde(default = "default_exec_timeout_s")]
    pub timeout_s: u64,
    #[serde(default)]
    pub parse_json: ExecJsonSource,
    #[serde(default)]
    pub expect: ExecExpect,
    #[serde(default)]
    pub save: BTreeMap<String, SaveSpec>,
    #[serde(default)]
    pub observe: Option<ObserveSpec>,
}

/// DynamoDB JSON-RPC actions supported by `type: dynamodb` steps.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DynamodbAction {
    GetItem,
    Query,
    Scan,
    PutItem,
    UpdateItem,
    DeleteItem,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DynamodbStep {
    pub name: String,
    #[serde(default)]
    pub role: Role,
    pub action: DynamodbAction,
    pub table: String,
    #[serde(default)]
    pub no_prefix: bool,
    #[serde(default = "default_true_spec")]
    pub consistent_read: bool,
    #[serde(default = "default_true_spec")]
    pub unmarshal: bool,
    #[serde(default = "default_empty_object")]
    pub payload: serde_json::Value,
    #[serde(default)]
    pub expect: Vec<Condition>,
    #[serde(default)]
    pub save: BTreeMap<String, SaveSpec>,
    #[serde(default)]
    pub observe: Option<ObserveSpec>,
}

/// SQS JSON-RPC actions supported by `type: sqs` steps.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SqsAction {
    GetQueueUrl,
    GetQueueAttributes,
    SendMessage,
    ReceiveMessage,
    PurgeQueue,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SqsStep {
    pub name: String,
    #[serde(default)]
    pub role: Role,
    pub action: SqsAction,
    #[serde(default)]
    pub queue: Option<String>,
    #[serde(default)]
    pub queue_url: Option<String>,
    #[serde(default = "default_empty_object")]
    pub payload: serde_json::Value,
    #[serde(default)]
    pub expect: Vec<Condition>,
    #[serde(default)]
    pub save: BTreeMap<String, SaveSpec>,
    #[serde(default)]
    pub observe: Option<ObserveSpec>,
}

/// Control action executed by a `type: chaos` step against a built-in chaos provider.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ChaosAction {
    SetFault,
    Reset,
    Flush,
    Deliver,
    Inspect,
}

/// Declarative chaos fault-injection, callback-delivery, or call-inspection step (`type: chaos`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ChaosStep {
    pub name: String,
    /// Optional explicit step role. When omitted, defaults to `setup` for
    /// `set_fault`/`reset`/`flush`/`deliver` without `expect`, and `proof` for
    /// `inspect` or whenever `expect` is non-empty.
    #[serde(default)]
    pub role: Option<Role>,
    pub provider: String,
    pub action: ChaosAction,
    #[serde(default)]
    pub fault: Option<ChaosFault>,
    #[serde(default)]
    pub route_path: Option<String>,
    #[serde(default)]
    pub skip_calls: usize,
    #[serde(default)]
    pub for_calls: Option<usize>,
    #[serde(default)]
    pub clear_calls: bool,
    #[serde(default)]
    pub callback: Option<ChaosCallback>,
    #[serde(default)]
    pub callbacks: Vec<ChaosCallback>,
    #[serde(default)]
    pub duplicate: Option<usize>,
    #[serde(default)]
    pub delay_between_ms: Option<u64>,
    #[serde(default)]
    pub reorder: bool,
    #[serde(default)]
    pub order: Option<Vec<usize>>,
    #[serde(default)]
    pub expect: Vec<Condition>,
    #[serde(default)]
    pub save: BTreeMap<String, SaveSpec>,
    #[serde(default)]
    pub observe: Option<ObserveSpec>,
}

impl ChaosStep {
    /// Returns the effective role: explicit `role` if set; otherwise `Proof` when
    /// `expect` is non-empty or `action == Inspect`, else `Setup`.
    pub fn effective_role(&self) -> Role {
        if let Some(r) = self.role {
            return r;
        }
        if !self.expect.is_empty() || self.action == ChaosAction::Inspect {
            Role::Proof
        } else {
            Role::Setup
        }
    }
}

/// Deterministic virtual clock mutation (`type: clock`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ClockAction {
    Advance { seconds: i64 },
    Set { epoch_ms: i64 },
    Reset,
}

/// Virtual clock control step (`type: clock`). Defaults to `role: setup`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ClockStep {
    pub name: String,
    #[serde(default = "default_setup_role")]
    pub role: Role,
    pub action: ClockAction,
    #[serde(default)]
    pub observe: Option<ObserveSpec>,
}

fn default_setup_role() -> Role {
    Role::Setup
}

// -----------------------------------------------------------------------------
// Conditions & Save specs
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Condition {
    pub path: String,
    /// `equals: null` deserializes as `Some(Value::Null)` (present and null),
    /// whereas an omitted `equals` field deserializes as `None`.
    #[serde(
        default,
        deserialize_with = "deserialize_present_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub equals: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub one_of: Option<Vec<serde_json::Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contains: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_contains: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exists: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub length: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occurrences: Option<Occurrences>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gt: Option<serde_json::Number>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gte: Option<serde_json::Number>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lt: Option<serde_json::Number>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lte: Option<serde_json::Number>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Occurrences {
    pub needle: String,
    pub count: usize,
}

fn deserialize_present_value<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<serde_json::Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    serde_json::Value::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, PartialEq)]
pub enum Operator<'a> {
    Equals(&'a serde_json::Value),
    OneOf(&'a [serde_json::Value]),
    Contains(&'a str),
    NotContains(&'a str),
    Exists(bool),
    Length(usize),
    Occurrences(&'a str, usize),
    Gt(&'a serde_json::Number),
    Gte(&'a serde_json::Number),
    Lt(&'a serde_json::Number),
    Lte(&'a serde_json::Number),
}

impl Condition {
    pub fn operator(&self) -> Result<Operator<'_>> {
        let mut ops = Vec::new();
        if let Some(v) = &self.equals {
            ops.push(Operator::Equals(v));
        }
        if let Some(list) = &self.one_of {
            if list.is_empty() {
                bail!("condition at '{}': one_of must be non-empty", self.path);
            }
            ops.push(Operator::OneOf(list));
        }
        if let Some(t) = &self.contains {
            ops.push(Operator::Contains(t));
        }
        if let Some(t) = &self.not_contains {
            ops.push(Operator::NotContains(t));
        }
        if let Some(e) = self.exists {
            ops.push(Operator::Exists(e));
        }
        if let Some(n) = self.length {
            ops.push(Operator::Length(n));
        }
        if let Some(o) = &self.occurrences {
            ops.push(Operator::Occurrences(&o.needle, o.count));
        }
        if let Some(n) = &self.gt {
            ops.push(Operator::Gt(n));
        }
        if let Some(n) = &self.gte {
            ops.push(Operator::Gte(n));
        }
        if let Some(n) = &self.lt {
            ops.push(Operator::Lt(n));
        }
        if let Some(n) = &self.lte {
            ops.push(Operator::Lte(n));
        }
        if matches!(
            ops.as_slice(),
            [Operator::Contains("") | Operator::NotContains("") | Operator::Occurrences("", _)]
        ) {
            bail!(
                "condition at '{}': substring/needle cannot be empty",
                self.path
            );
        }
        match ops.len() {
            1 => Ok(ops.remove(0)),
            0 => bail!(
                "condition at '{}' must declare an operator (equals, one_of, contains, not_contains, exists, length, occurrences, gt, gte, lt, lte)",
                self.path
            ),
            _ => bail!(
                "condition at '{}' must declare only one operator",
                self.path
            ),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum SaveSpec {
    Path(String),
    Extract(ExtractSave),
    Integrity(IntegritySave),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ExtractSave {
    pub path: String,
    pub regex: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct IntegritySave {
    pub integrity: SriAlgorithm,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SriAlgorithm {
    Sha256,
    Sha384,
    Sha512,
}

// -----------------------------------------------------------------------------
// Loading & validation
// -----------------------------------------------------------------------------

impl ReproductionSpec {
    /// Reads and validates a reproduction YAML file from disk.
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read reproduction {}", path.display()))?;
        Self::parse_str(&text)
            .with_context(|| format!("invalid reproduction in {}", path.display()))
    }

    /// Parses and validates a reproduction YAML string.
    pub fn parse_str(yaml: &str) -> Result<Self> {
        let spec: Self = serde_yaml::from_str(yaml).context("failed to parse reproduction YAML")?;
        spec.validate()?;
        Ok(spec)
    }

    /// Structural validation independent of `anabasis.yaml`.
    pub fn validate(&self) -> Result<()> {
        let id_ok = !self.id.is_empty()
            && self.id != "."
            && self.id != ".."
            && self
                .id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
        if !id_ok {
            bail!(
                "id '{}': only ASCII letters, digits, '.', '-', '_' (not '.' or '..')",
                self.id
            );
        }
        if self.title.trim().is_empty() {
            bail!("title cannot be empty");
        }
        if self.source.trim().is_empty() {
            bail!("source cannot be empty");
        }
        let mut seen_tags = BTreeSet::new();
        for tag in &self.tags {
            if !is_valid_tag(tag) {
                bail!("tag '{tag}': must match ^[a-z0-9][a-z0-9_-]{{0,63}}$");
            }
            if !seen_tags.insert(tag.as_str()) {
                bail!("tags: duplicate tag '{tag}'");
            }
        }
        if self.steps.is_empty() {
            bail!("reproduction '{}' must contain at least one step", self.id);
        }
        let has_proof = self.steps.iter().any(|s| s.role() == Role::Proof);
        let has_strict_formal = self
            .formal
            .as_ref()
            .is_some_and(|f| f.mode == FormalMode::Strict);
        if !has_proof && !has_strict_formal {
            bail!(
                "reproduction '{}' must contain at least one proof step (or a strict formal spec)",
                self.id
            );
        }

        self.validate_requires()?;
        if let Some(formal) = &self.formal {
            self.validate_formal(formal)?;
        }
        if self.requires.forge_origin_ip && !self.steps.iter().any(step_forges_origin_ip) {
            bail!(
                "requires.forge_origin_ip is true, but no step sends x-forwarded-for or x-real-ip"
            );
        }

        for step in &self.steps {
            self.validate_step(step)?;
            if !self.requires.services.is_empty() {
                let mut used = Vec::new();
                collect_step_services(step, &mut used);
                if let Some(outside) = used.iter().find(|s| !self.requires.services.contains(s)) {
                    bail!(
                        "step '{}': references service '{outside}', which is not in requires.services",
                        step.name()
                    );
                }
            }
        }
        Ok(())
    }

    /// Cross-validates this reproduction against a loaded `ProjectConfig`.
    pub fn validate_against_config(&self, config: &ProjectConfig) -> Result<()> {
        if self.requires.providers.len() > config.providers.max_per_run {
            bail!(
                "reproduction '{}' declares {} providers, exceeding config providers.max_per_run ({})",
                self.id,
                self.requires.providers.len(),
                config.providers.max_per_run
            );
        }
        for (k, v) in &self.requires.flags {
            env_guard::validate_env(EnvOrigin::Flag, k, v, &config.env_guard)
                .context("requires.flags")?;
        }
        for (k, v) in &self.requires.env {
            env_guard::validate_env(EnvOrigin::Env, k, v, &config.env_guard)
                .context("requires.env")?;
        }
        for p in &self.requires.providers {
            for (k, v) in &p.env {
                env_guard::validate_provider_env(k, v, &config.env_guard)
                    .with_context(|| format!("requires.providers '{}': env", p.name))?;
            }
            if let Some(var) = &p.env_var {
                env_guard::validate_env(
                    EnvOrigin::Env,
                    var,
                    "http://127.0.0.1:1",
                    &config.env_guard,
                )
                .with_context(|| format!("requires.providers '{}': env_var", p.name))?;
            }
        }
        let mut active_chaos_vars: BTreeMap<String, String> = BTreeMap::new();
        for cp in &config.chaos_providers {
            if let Some(var) = &cp.env_var {
                active_chaos_vars.insert(cp.name.clone(), var.clone());
            }
        }
        for cp in &self.requires.chaos_providers {
            chaos::validate_chaos_provider_env(cp, &config.env_guard)?;
            if let Some(var) = &cp.env_var {
                active_chaos_vars.insert(cp.name.clone(), var.clone());
            } else {
                active_chaos_vars.remove(&cp.name);
            }
        }
        let mut seen_merged_vars = BTreeSet::new();
        for (name, var) in &active_chaos_vars {
            if !seen_merged_vars.insert(var.as_str()) {
                bail!("chaos provider '{name}': duplicate env_var '{var}' across config and spec");
            }
            if self.requires.env.contains_key(var) {
                bail!("chaos provider '{name}': env_var '{var}' is also set in requires.env");
            }
            if self
                .requires
                .providers
                .iter()
                .any(|p| p.env_var.as_deref() == Some(var.as_str()))
            {
                bail!("chaos provider '{name}': env_var '{var}' collides with requires.providers");
            }
        }
        for svc in &self.requires.services {
            if !config.services.contains_key(svc) {
                bail!("requires.services references unknown service '{svc}'");
            }
        }
        for step in &self.steps {
            validate_step_against_config(step, self, config, self.requires.forge_origin_ip)?;
        }
        if let Some(formal) = &self.formal {
            for (name, probe) in &formal.probes {
                match probe {
                    FormalProbe::Http {
                        service,
                        persona,
                        headers,
                        ..
                    } => {
                        if !config.services.contains_key(service) {
                            bail!("formal.probes.{name}: unknown service '{service}'");
                        }
                        if let Some(p) = persona
                            && !config.personas.contains_key(p)
                        {
                            bail!("formal.probes.{name}: unknown persona '{p}'");
                        }
                        for (hk, hv) in headers {
                            env_guard::validate_header(hk, hv, &config.env_guard)
                                .with_context(|| format!("formal.probes.{name}"))?;
                        }
                    }
                    FormalProbe::Dynamodb { .. } | FormalProbe::Sqs { .. }
                        if config.aws.is_none() =>
                    {
                        bail!(
                            "formal.probes.{name}: requires 'aws' configuration in anabasis.yaml"
                        );
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    fn validate_requires(&self) -> Result<()> {
        let mut req_services = BTreeSet::new();
        for svc in &self.requires.services {
            if svc.trim().is_empty() {
                bail!("requires.services cannot contain an empty service name");
            }
            if !req_services.insert(svc) {
                bail!("requires.services: duplicate service '{svc}'");
            }
        }

        let mut prov_names = BTreeSet::new();
        let mut prov_vars = BTreeSet::new();
        for p in &self.requires.providers {
            if !PROVIDER_NAME.is_match(&p.name) {
                bail!(
                    "requires.providers '{}': name must use lowercase ASCII, digits, and '-'",
                    p.name
                );
            }
            if !prov_names.insert(&p.name) {
                bail!("requires.providers '{}': duplicate provider name", p.name);
            }
            if p.script.trim().is_empty() || p.script.split('/').any(|seg| seg == "..") {
                bail!(
                    "requires.providers '{}': script must be non-empty and free of '..'",
                    p.name
                );
            }
            for arg in &p.args {
                env_guard::validate_provider_arg(arg)
                    .with_context(|| format!("requires.providers '{}'", p.name))?;
            }
            if let Some(var) = &p.env_var {
                if !prov_vars.insert(var) {
                    bail!("requires.providers '{}': duplicate env_var '{var}'", p.name);
                }
                if self.requires.env.contains_key(var) {
                    bail!(
                        "requires.providers '{}': env_var '{var}' is also set in requires.env",
                        p.name
                    );
                }
            }
        }

        let mut chaos_names = BTreeSet::new();
        for cp in &self.requires.chaos_providers {
            chaos::validate_chaos_provider(cp)?;
            if !chaos_names.insert(&cp.name) {
                bail!(
                    "requires.chaos_providers '{}': duplicate chaos provider name",
                    cp.name
                );
            }
            if prov_names.contains(&cp.name) {
                bail!(
                    "requires.chaos_providers '{}': collides with requires.providers name",
                    cp.name
                );
            }
            if let Some(var) = &cp.env_var {
                if !prov_vars.insert(var) {
                    bail!(
                        "requires.chaos_providers '{}': duplicate env_var '{var}'",
                        cp.name
                    );
                }
                if self.requires.env.contains_key(var) {
                    bail!(
                        "requires.chaos_providers '{}': env_var '{var}' is also set in requires.env",
                        cp.name
                    );
                }
            }
        }

        let mut redis_keys = BTreeSet::new();
        for r in &self.requires.redis {
            let text = env_guard::redis_value_text(&r.value);
            env_guard::validate_redis_entry(&r.key, &text)
                .with_context(|| format!("requires.redis '{}'", r.key))?;
            if r.ttl_s == Some(0) {
                bail!("requires.redis '{}': ttl_s must be >= 1", r.key);
            }
            if !redis_keys.insert(&r.key) {
                bail!("requires.redis '{}': duplicate key", r.key);
            }
        }

        for f in &self.requires.fixtures {
            if f.name.trim().is_empty() || f.sql.trim().is_empty() {
                bail!("requires.fixtures: each fixture requires non-empty name and sql");
            }
        }
        Ok(())
    }

    fn validate_formal(&self, formal: &FormalSpec) -> Result<()> {
        if formal.spec.trim().is_empty()
            || formal.spec.split('/').any(|s| s == "..")
            || !formal.spec.ends_with(".tla")
        {
            bail!(
                "formal.spec '{}': must be a .tla path without '..'",
                formal.spec
            );
        }
        if let Some(cfg) = &formal.cfg
            && (cfg.trim().is_empty() || cfg.split('/').any(|s| s == ".."))
        {
            bail!("formal.cfg '{cfg}': must be non-empty and free of '..'");
        }
        if formal.specification.is_some() && (formal.init.is_some() || formal.next.is_some()) {
            bail!("formal: specification cannot be combined with init/next");
        }
        if formal.init.is_some() != formal.next.is_some() {
            bail!("formal: init and next must either both be set or both omitted");
        }
        if let Some(h) = formal.hidden
            && h > MAX_FORMAL_HIDDEN
        {
            bail!("formal.hidden must be <= {MAX_FORMAL_HIDDEN}, got {h}");
        }
        if let Some(limit) = formal.limit
            && (limit == 0 || limit > MAX_FORMAL_LIMIT)
        {
            bail!("formal.limit must be 1..={MAX_FORMAL_LIMIT}, got {limit}");
        }
        for (name, probe) in &formal.probes {
            if !VAR_NAME.is_match(name) {
                bail!("formal.probes '{name}': invalid probe identifier");
            }
            match probe {
                FormalProbe::Sql { query } => {
                    if query.trim().is_empty() {
                        bail!("formal.probes.{name}: sql query cannot be empty");
                    }
                }
                FormalProbe::Http { service, path, .. } => {
                    if service.trim().is_empty() {
                        bail!("formal.probes.{name}: service cannot be empty");
                    }
                    if !path.starts_with('/') {
                        bail!("formal.probes.{name}: path must start with '/'");
                    }
                }
                FormalProbe::Redis { key, keys, queue } => {
                    let count = usize::from(key.is_some())
                        + usize::from(keys.is_some())
                        + usize::from(queue.is_some());
                    if count != 1 {
                        bail!(
                            "formal.probes.{name}: redis probe must specify exactly one of key, keys, or queue"
                        );
                    }
                    if let Some(k) = key
                        && !env_guard::is_valid_redis_key(&json_match::strip_vars(k), false)
                    {
                        bail!("formal.probes.{name}: invalid redis key '{k}'");
                    }
                    if let Some(p) = keys
                        && !env_guard::is_valid_redis_key(&json_match::strip_vars(p), true)
                    {
                        bail!("formal.probes.{name}: invalid redis keys pattern '{p}'");
                    }
                    if let Some(q) = queue
                        && !QUEUE_NAME.is_match(q)
                    {
                        bail!("formal.probes.{name}: invalid redis queue '{q}'");
                    }
                }
                FormalProbe::Exec {
                    command,
                    cwd,
                    timeout_s,
                    ..
                } => {
                    if command.trim().is_empty() {
                        bail!("formal.probes.{name}: exec command cannot be empty");
                    }
                    if let Some(c) = cwd
                        && c.trim().is_empty()
                    {
                        bail!("formal.probes.{name}: exec cwd cannot be empty");
                    }
                    if !(1..=MAX_EXEC_PROBE_TIMEOUT_S).contains(timeout_s) {
                        bail!(
                            "formal.probes.{name}: exec timeout_s must be 1..={MAX_EXEC_PROBE_TIMEOUT_S}"
                        );
                    }
                }
                FormalProbe::Dynamodb { table, payload, .. } => {
                    if table.trim().is_empty() {
                        bail!("formal.probes.{name}: dynamodb table cannot be empty");
                    }
                    if !payload.is_object() {
                        bail!("formal.probes.{name}: dynamodb payload must be a JSON object");
                    }
                }
                FormalProbe::Sqs {
                    queue,
                    queue_url,
                    payload,
                } => {
                    if !payload.is_object() {
                        bail!("formal.probes.{name}: sqs payload must be a JSON object");
                    }
                    if queue.is_some() && queue_url.is_some() {
                        bail!(
                            "formal.probes.{name}: sqs probe cannot set both queue and queue_url"
                        );
                    }
                    let has_url_in_payload = payload.get("QueueUrl").is_some();
                    if queue.is_none() && queue_url.is_none() && !has_url_in_payload {
                        bail!(
                            "formal.probes.{name}: sqs probe must specify queue, queue_url, or payload.QueueUrl"
                        );
                    }
                }
            }
        }
        if let Some(defaults) = &formal.observe_defaults {
            validate_observe_defaults(defaults, formal).context("formal.observe_defaults")?;
        }
        if let Some(init_obs) = &formal.initial {
            validate_observe(init_obs, formal).context("formal.initial")?;
        }
        Ok(())
    }

    fn validate_step(&self, step: &Step) -> Result<()> {
        let ctx = || format!("step '{}'", step.name());
        if step.name().trim().is_empty() {
            bail!("step name cannot be empty");
        }
        if let Some(obs) = step.observe() {
            let Some(formal) = &self.formal else {
                bail!("{}: observe requires top-level formal: block", ctx());
            };
            validate_observe(obs, formal).with_context(|| format!("{}: observe", ctx()))?;
        }

        let conditions: &[Condition] = match step {
            Step::Http(h) => {
                self.validate_http_request(&h.as_request())
                    .with_context(ctx)?;
                h.expect.status.validate().with_context(ctx)?;
                validate_saves(&h.save, true).with_context(ctx)?;
                for c in &h.expect.headers {
                    c.operator().with_context(ctx)?;
                    if !HEADER_NAME.is_match(&c.path) {
                        bail!(
                            "{}: expect.headers '{}': header name must be lowercase ASCII, digits, and '-'",
                            ctx(),
                            c.path
                        );
                    }
                }
                if let Some(raw) = &h.expect.raw {
                    if raw.min_bytes.is_none()
                        && raw.starts_with.is_none()
                        && raw.integrity.is_none()
                    {
                        bail!("{}: expect.raw must specify at least one check", ctx());
                    }
                    if let Some(integrity) = &raw.integrity
                        && !is_valid_integrity_or_var(integrity)
                    {
                        bail!(
                            "{}: expect.raw.integrity must be <sha256|sha384|sha512>-<base64> or a single {{{{var}}}}",
                            ctx()
                        );
                    }
                    if let Some(sw) = &raw.starts_with
                        && (sw.is_empty()
                            || sw.len() > 64
                            || !sw.chars().all(|c| (' '..='~').contains(&c)))
                    {
                        bail!(
                            "{}: expect.raw.starts_with must be 1..=64 printable ASCII chars",
                            ctx()
                        );
                    }
                }
                &h.expect.body
            }
            Step::HttpConcurrent(s) => {
                if !(2..=MAX_CONCURRENT_REQUESTS).contains(&s.requests.len()) {
                    bail!(
                        "{}: requests must contain 2..={MAX_CONCURRENT_REQUESTS} items",
                        ctx()
                    );
                }
                for (i, req) in s.requests.iter().enumerate() {
                    self.validate_http_request(req)
                        .with_context(|| format!("{}: request {}", ctx(), i + 1))?;
                }
                s.expect.status.validate().with_context(ctx)?;
                let mut total = 0usize;
                for (&st, &n) in &s.expect.counts {
                    if !s.expect.status.accepts(st) {
                        bail!(
                            "{}: expect.counts status {st} is not accepted by expect.status",
                            ctx()
                        );
                    }
                    total = total.saturating_add(n);
                }
                if total > s.requests.len() {
                    bail!(
                        "{}: expect.counts sum ({total}) exceeds requests.len() ({})",
                        ctx(),
                        s.requests.len()
                    );
                }
                for (i, g) in s.expect.responses.iter().enumerate() {
                    let gctx = || format!("{}: expect.responses[{i}]", ctx());
                    if g.body.is_empty() {
                        bail!("{}: body conditions must be non-empty", gctx());
                    }
                    if g.count == 0 || g.count > s.requests.len() {
                        bail!("{}: count must be 1..={}", gctx(), s.requests.len());
                    }
                    if let Some(st) = &g.status {
                        st.validate().with_context(gctx)?;
                        let group_statuses: &[u16] = match st {
                            StatusExpect::Single(code) => std::slice::from_ref(code),
                            StatusExpect::OneOf(l) => &l.one_of,
                        };
                        if let Some(bad) = group_statuses
                            .iter()
                            .find(|code| !s.expect.status.accepts(**code))
                        {
                            bail!(
                                "{}: status {bad} is not accepted by outer expect.status",
                                gctx()
                            );
                        }
                    }
                    for c in &g.body {
                        c.operator().with_context(gctx)?;
                    }
                    if !g.save.is_empty() && g.count != 1 {
                        bail!("{}: save is only allowed when count == 1", gctx());
                    }
                    validate_saves(&g.save, false).with_context(gctx)?;
                }
                &s.expect.body
            }
            Step::Sql(s) => {
                if s.query.trim().is_empty() {
                    bail!("{}: query cannot be empty", ctx());
                }
                validate_saves(&s.save, false).with_context(ctx)?;
                &s.expect
            }
            Step::SqlWrite(s) => {
                if s.role != Role::Setup {
                    bail!("{}: sql_write requires role: setup", ctx());
                }
                if s.statement.trim().is_empty() {
                    bail!("{}: statement cannot be empty", ctx());
                }
                &[]
            }
            Step::Redis(r) => {
                let sources = usize::from(r.key.is_some())
                    + usize::from(r.keys.is_some())
                    + usize::from(r.queue.is_some());
                if sources != 1 {
                    bail!(
                        "{}: redis requires exactly one of key, keys, or queue",
                        ctx()
                    );
                }
                if let Some(k) = &r.key
                    && !env_guard::is_valid_redis_key(&json_match::strip_vars(k), false)
                {
                    bail!("{}: invalid redis key '{k}'", ctx());
                }
                if let Some(p) = &r.keys
                    && !env_guard::is_valid_redis_key(&json_match::strip_vars(p), true)
                {
                    bail!("{}: invalid redis keys pattern '{p}'", ctx());
                }
                if let Some(q) = &r.queue
                    && !QUEUE_NAME.is_match(q)
                {
                    bail!(
                        "{}: queue '{q}': only lowercase ASCII, digits, and '-'",
                        ctx()
                    );
                }
                if !r.filter.is_empty() && r.queue.is_none() {
                    bail!("{}: filter is only valid with queue", ctx());
                }
                if r.expect.is_empty() && r.save.is_empty() {
                    bail!("{}: redis requires at least one expect or save", ctx());
                }
                for c in &r.filter {
                    c.operator().with_context(ctx)?;
                }
                validate_saves(&r.save, false).with_context(ctx)?;
                &r.expect
            }
            Step::RedisWrite(e) => {
                if e.role != Role::Setup {
                    bail!("{}: redis_write requires role: setup", ctx());
                }
                let ops = usize::from(e.delete.is_some())
                    + usize::from(e.delete_pattern.is_some())
                    + usize::from(e.set.is_some())
                    + usize::from(e.hset.is_some());
                if ops != 1 {
                    bail!(
                        "{}: redis_write requires exactly one of delete, delete_pattern, set, or hset",
                        ctx()
                    );
                }
                if let Some(keys) = &e.delete {
                    if keys.is_empty() || keys.len() > MAX_REDIS_DELETE_KEYS {
                        bail!(
                            "{}: delete requires 1..={MAX_REDIS_DELETE_KEYS} keys",
                            ctx()
                        );
                    }
                    if let Some(bad) = keys
                        .iter()
                        .find(|k| !env_guard::is_valid_redis_key(&json_match::strip_vars(k), false))
                    {
                        bail!("{}: invalid redis delete key '{bad}'", ctx());
                    }
                }
                if let Some(pat) = &e.delete_pattern
                    && !env_guard::is_valid_delete_pattern(&json_match::strip_vars(pat))
                {
                    bail!(
                        "{}: delete_pattern '{pat}' must contain '*' with a non-empty prefix before it",
                        ctx()
                    );
                }
                if let Some(set) = &e.set {
                    if !env_guard::is_valid_redis_key(&json_match::strip_vars(&set.key), false) {
                        bail!("{}: invalid redis set key '{}'", ctx(), set.key);
                    }
                    env_guard::validate_redis_value(&env_guard::redis_value_text(&set.value))
                        .with_context(|| format!("{}: set '{}'", ctx(), set.key))?;
                    if set.ttl_ms == Some(0) {
                        bail!("{}: set.ttl_ms must be >= 1", ctx());
                    }
                }
                if let Some(hset) = &e.hset {
                    if !env_guard::is_valid_redis_key(&json_match::strip_vars(&hset.key), false)
                        || !env_guard::is_valid_redis_key(
                            &json_match::strip_vars(&hset.field),
                            false,
                        )
                    {
                        bail!(
                            "{}: invalid redis hset key '{}' or field '{}'",
                            ctx(),
                            hset.key,
                            hset.field
                        );
                    }
                    env_guard::validate_redis_value(&env_guard::redis_value_text(&hset.value))
                        .with_context(|| format!("{}: hset '{}'", ctx(), hset.key))?;
                }
                if e.deleted.is_some() && e.delete.is_none() && e.delete_pattern.is_none() {
                    bail!(
                        "{}: deleted is only valid with delete or delete_pattern",
                        ctx()
                    );
                }
                &[]
            }
            Step::Compute(c) => {
                if !VAR_NAME.is_match(&c.save) {
                    bail!("{}: save '{}' is not a valid variable name", ctx(), c.save);
                }
                let ops = usize::from(c.hmac.is_some())
                    + usize::from(c.totp.is_some())
                    + usize::from(c.basic.is_some());
                if ops != 1 {
                    bail!(
                        "{}: compute requires exactly one of hmac, totp, or basic",
                        ctx()
                    );
                }
                if let Some(h) = &c.hmac
                    && (h.message.is_empty() || h.message.len() > MAX_HMAC_MESSAGE_BYTES)
                {
                    bail!(
                        "{}: hmac.message must be 1..={MAX_HMAC_MESSAGE_BYTES} bytes",
                        ctx()
                    );
                }
                if let Some(t) = &c.totp
                    && !env_guard::is_single_var(&t.secret)
                {
                    bail!("{}: totp.secret must be a single {{{{var}}}}", ctx());
                }
                if let Some(b) = &c.basic
                    && (b.username.is_empty() || b.password.is_empty())
                {
                    bail!("{}: basic requires non-empty username and password", ctx());
                }
                &[]
            }
            Step::Log(l) => {
                if l.service.trim().is_empty() {
                    bail!("{}: log.service cannot be empty", ctx());
                }
                match (&l.contains, &l.not_contains) {
                    (Some(t), None) | (None, Some(t)) if !t.is_empty() => {}
                    _ => bail!(
                        "{}: log requires exactly one non-empty contains or not_contains",
                        ctx()
                    ),
                }
                &[]
            }
            Step::Sleep(s) => {
                if !(1..=MAX_SLEEP_S).contains(&s.seconds) {
                    bail!("{}: seconds must be 1..={MAX_SLEEP_S}", ctx());
                }
                &[]
            }
            Step::WaitUntil(w) => {
                if w.timeout_s == 0 || w.timeout_s > MAX_WAIT_TIMEOUT_S {
                    bail!("{}: timeout_s must be 1..={MAX_WAIT_TIMEOUT_S}", ctx());
                }
                if w.interval_s == 0 || w.interval_s > w.timeout_s {
                    bail!("{}: interval_s must be 1..=timeout_s", ctx());
                }
                let allowed_inner = match w.step.as_ref() {
                    Step::Http(_) | Step::Sql(_) | Step::Log(_) | Step::Redis(_) => true,
                    Step::Dynamodb(d) => matches!(
                        d.action,
                        DynamodbAction::GetItem | DynamodbAction::Query | DynamodbAction::Scan
                    ),
                    Step::Sqs(s) => matches!(
                        s.action,
                        SqsAction::GetQueueUrl
                            | SqsAction::GetQueueAttributes
                            | SqsAction::ReceiveMessage
                    ),
                    Step::Chaos(c) => c.action == ChaosAction::Inspect,
                    _ => false,
                };
                if !allowed_inner {
                    bail!(
                        "{}: wait_until only wraps http, sql, log, redis, chaos inspect, or read-only dynamodb/sqs steps",
                        ctx()
                    );
                }
                return self.validate_step(&w.step).with_context(ctx);
            }
            Step::Exec(e) => {
                if e.command.trim().is_empty() {
                    bail!("{}: exec command cannot be empty", ctx());
                }
                if let Some(cwd) = &e.cwd
                    && cwd.trim().is_empty()
                {
                    bail!("{}: exec cwd cannot be empty", ctx());
                }
                if !(1..=MAX_EXEC_TIMEOUT_S).contains(&e.timeout_s) {
                    bail!("{}: exec timeout_s must be 1..={MAX_EXEC_TIMEOUT_S}", ctx());
                }
                for key in &e.inherit_env {
                    let lower = key.to_ascii_lowercase();
                    if key.trim().is_empty()
                        || key.contains('=')
                        || key.chars().any(char::is_whitespace)
                    {
                        bail!("{}: invalid inherit_env entry '{key}'", ctx());
                    }
                    if lower.ends_with("_proxy") || lower == "proxy" {
                        bail!(
                            "{}: inherit_env cannot include proxy variable '{key}'",
                            ctx()
                        );
                    }
                }
                if let ExecJsonSource::File(path) = &e.parse_json
                    && (path.trim().is_empty()
                        || Path::new(path).is_absolute()
                        || path.split(['/', '\\']).any(|seg| seg == ".."))
                {
                    bail!(
                        "{}: parse_json.file '{path}' must be a non-empty relative path free of '..'",
                        ctx()
                    );
                }
                if e.parse_json == ExecJsonSource::None && !e.expect.json.is_empty() {
                    bail!(
                        "{}: expect.json requires parse_json: stdout or parse_json: {{ file: ... }}",
                        ctx()
                    );
                }
                for needle in e
                    .expect
                    .stdout_contains
                    .iter()
                    .chain(&e.expect.stdout_not_contains)
                {
                    if needle.is_empty() {
                        bail!(
                            "{}: stdout_contains/stdout_not_contains cannot contain empty string",
                            ctx()
                        );
                    }
                }
                validate_saves(&e.save, false).with_context(ctx)?;
                &e.expect.json
            }
            Step::Dynamodb(d) => {
                if d.table.trim().is_empty() {
                    bail!("{}: dynamodb table cannot be empty", ctx());
                }
                if !d.payload.is_object() {
                    bail!("{}: dynamodb payload must be a JSON object", ctx());
                }
                validate_saves(&d.save, false).with_context(ctx)?;
                &d.expect
            }
            Step::Sqs(s) => {
                if !s.payload.is_object() {
                    bail!("{}: sqs payload must be a JSON object", ctx());
                }
                if s.queue.is_some() && s.queue_url.is_some() {
                    bail!(
                        "{}: sqs step cannot specify both queue and queue_url",
                        ctx()
                    );
                }
                match s.action {
                    SqsAction::GetQueueUrl => {
                        let has_name = s.queue.as_deref().is_some_and(|q| !q.trim().is_empty())
                            || s.payload.get("QueueName").is_some();
                        if !has_name {
                            bail!(
                                "{}: sqs get_queue_url requires queue or payload.QueueName",
                                ctx()
                            );
                        }
                    }
                    SqsAction::GetQueueAttributes
                    | SqsAction::SendMessage
                    | SqsAction::ReceiveMessage
                    | SqsAction::PurgeQueue => {
                        let has_target = s.queue.as_deref().is_some_and(|q| !q.trim().is_empty())
                            || s.queue_url.as_deref().is_some_and(|u| !u.trim().is_empty())
                            || s.payload.get("QueueUrl").is_some();
                        if !has_target {
                            bail!(
                                "{}: sqs step requires queue, queue_url, or payload.QueueUrl",
                                ctx()
                            );
                        }
                    }
                }
                validate_saves(&s.save, false).with_context(ctx)?;
                &s.expect
            }
            Step::Chaos(c) => {
                if !chaos::is_valid_chaos_name(&c.provider) {
                    bail!(
                        "{}: chaos provider '{}' must match ^[a-z0-9][a-z0-9-]{{0,63}}$",
                        ctx(),
                        c.provider
                    );
                }
                let has_deliver_opts = c.callback.is_some()
                    || !c.callbacks.is_empty()
                    || c.duplicate.is_some()
                    || c.delay_between_ms.is_some()
                    || c.reorder
                    || c.order.is_some();
                let has_fault_opts = c.fault.is_some()
                    || c.route_path.is_some()
                    || c.skip_calls > 0
                    || c.for_calls.is_some();

                match c.action {
                    ChaosAction::SetFault => {
                        let Some(fault) = &c.fault else {
                            bail!("{}: chaos action 'set_fault' requires 'fault'", ctx());
                        };
                        chaos::validate_chaos_fault(fault).with_context(ctx)?;
                        if let Some(rp) = &c.route_path {
                            chaos::validate_route_pattern(rp).with_context(ctx)?;
                        }
                        if c.for_calls == Some(0) {
                            bail!("{}: for_calls must be >= 1 when set", ctx());
                        }
                        if c.clear_calls
                            || has_deliver_opts
                            || !c.expect.is_empty()
                            || !c.save.is_empty()
                        {
                            bail!(
                                "{}: chaos action 'set_fault' does not accept clear_calls, deliver options, expect, or save",
                                ctx()
                            );
                        }
                    }
                    ChaosAction::Reset => {
                        if has_fault_opts
                            || has_deliver_opts
                            || !c.expect.is_empty()
                            || !c.save.is_empty()
                        {
                            bail!("{}: chaos action 'reset' only accepts clear_calls", ctx());
                        }
                    }
                    ChaosAction::Flush => {
                        if has_fault_opts || c.clear_calls || has_deliver_opts {
                            bail!(
                                "{}: chaos action 'flush' only accepts expect, save, and observe",
                                ctx()
                            );
                        }
                        validate_saves(&c.save, false).with_context(ctx)?;
                    }
                    ChaosAction::Deliver => {
                        if has_fault_opts || c.clear_calls {
                            bail!(
                                "{}: chaos action 'deliver' does not accept set_fault/reset fields",
                                ctx()
                            );
                        }
                        match (&c.callback, c.callbacks.is_empty()) {
                            (Some(cb), true) => {
                                chaos::validate_chaos_callback(cb).with_context(ctx)?;
                                if c.reorder || c.order.is_some() {
                                    bail!(
                                        "{}: reorder/order on deliver requires 'callbacks' list (>= 2 items)",
                                        ctx()
                                    );
                                }
                            }
                            (None, false) => {
                                for (i, cb) in c.callbacks.iter().enumerate() {
                                    chaos::validate_chaos_callback(cb)
                                        .with_context(|| format!("{}: callbacks[{i}]", ctx()))?;
                                }
                                if c.reorder && c.order.is_some() {
                                    bail!("{}: reorder and order are mutually exclusive", ctx());
                                }
                                if c.reorder && c.callbacks.len() < 2 {
                                    bail!("{}: reorder requires at least 2 callbacks", ctx());
                                }
                                if let Some(ord) = &c.order {
                                    if c.callbacks.len() < 2 {
                                        bail!("{}: order requires at least 2 callbacks", ctx());
                                    }
                                    chaos::validate_reorder_permutation(ord, c.callbacks.len())
                                        .with_context(ctx)?;
                                }
                            }
                            _ => bail!(
                                "{}: chaos action 'deliver' requires exactly one of 'callback' or non-empty 'callbacks'",
                                ctx()
                            ),
                        }
                        if let Some(times) = c.duplicate
                            && !(MIN_DUPLICATE_TIMES..=MAX_DUPLICATE_TIMES).contains(&times)
                        {
                            bail!(
                                "{}: duplicate must be {MIN_DUPLICATE_TIMES}..={MAX_DUPLICATE_TIMES}, got {times}",
                                ctx()
                            );
                        }
                        if let Some(ms) = c.delay_between_ms
                            && ms > MAX_CHAOS_DELAY_MS
                        {
                            bail!(
                                "{}: delay_between_ms must be 0..={MAX_CHAOS_DELAY_MS}, got {ms}",
                                ctx()
                            );
                        }
                        validate_saves(&c.save, false).with_context(ctx)?;
                    }
                    ChaosAction::Inspect => {
                        if has_fault_opts || c.clear_calls || has_deliver_opts {
                            bail!(
                                "{}: chaos action 'inspect' only accepts expect, save, and observe",
                                ctx()
                            );
                        }
                        validate_saves(&c.save, false).with_context(ctx)?;
                    }
                }
                &c.expect
            }
            Step::Clock(c) => {
                match c.action {
                    ClockAction::Advance { seconds } => {
                        if seconds.checked_mul(1000).is_none() {
                            bail!("{}: clock advance seconds overflows milliseconds", ctx());
                        }
                    }
                    ClockAction::Set { epoch_ms } => {
                        if epoch_ms < 0 {
                            bail!("{}: clock set epoch_ms must be >= 0", ctx());
                        }
                    }
                    ClockAction::Reset => {}
                }
                &[]
            }
        };

        for c in conditions {
            c.operator().with_context(ctx)?;
        }
        Ok(())
    }

    fn validate_http_request(&self, r: &HttpRequest) -> Result<()> {
        if !r.path.starts_with('/') {
            bail!("path '{}' must start with '/'", r.path);
        }
        match (&r.service, &r.provider) {
            (Some(svc), None) if !svc.trim().is_empty() => {}
            (None, Some(prov)) => {
                if !PROVIDER_NAME.is_match(prov) {
                    bail!("provider '{prov}': name must match ^[a-z0-9][a-z0-9-]{{0,63}}$");
                }
                if r.persona.is_some() {
                    bail!("provider requests cannot specify persona");
                }
            }
            _ => bail!("declare exactly one of service or provider"),
        }
        for (name, value) in &r.headers {
            if self.requires.forge_origin_ip && ORIGIN_IP_HEADERS.contains(&name.as_str()) {
                env_guard::validate_origin_ip_header(name, value)?;
            } else if !self.requires.forge_origin_ip && ORIGIN_IP_HEADERS.contains(&name.as_str()) {
                bail!("header '{name}' requires requires.forge_origin_ip: true");
            } else {
                env_guard::validate_header_structure(name, value)?;
            }
        }
        let body_kinds = usize::from(r.body.is_some())
            + usize::from(r.body_text.is_some())
            + usize::from(r.multipart.is_some());
        if body_kinds > 1 {
            bail!("body, body_text, and multipart are mutually exclusive");
        }
        if let Some(bt) = &r.body_text
            && (bt.is_empty() || bt.len() > MAX_BODY_TEXT_BYTES)
        {
            bail!("body_text must be 1..={MAX_BODY_TEXT_BYTES} bytes");
        }
        if r.persona.is_some() && r.headers.contains_key("authorization") {
            bail!("persona already sets the authorization header");
        }
        if r.basic.is_some() && (r.persona.is_some() || r.headers.contains_key("authorization")) {
            bail!("basic cannot be combined with persona or headers.authorization");
        }
        if let Some(parts) = &r.multipart {
            if parts.is_empty() {
                bail!("multipart must contain at least one part");
            }
            if r.headers.contains_key("content-type") {
                bail!("do not set content-type header when using multipart");
            }
            for p in parts {
                let sources = usize::from(p.value.is_some())
                    + usize::from(p.content.is_some())
                    + usize::from(p.content_base64.is_some())
                    + usize::from(p.file.is_some());
                if sources != 1 {
                    bail!(
                        "multipart field '{}': declare exactly one of value, content, content_base64, or file",
                        p.field
                    );
                }
                if p.value.is_some() && (p.filename.is_some() || p.content_type.is_some()) {
                    bail!(
                        "multipart field '{}': filename and content_type only apply to file parts",
                        p.field
                    );
                }
                if let Some(f) = &p.file
                    && (f.starts_with('/')
                        || f.split('/')
                            .any(|seg| seg.is_empty() || seg == ".." || seg.starts_with('.')))
                {
                    bail!(
                        "multipart field '{}': file '{f}' must be a relative path without '..' or hidden components",
                        p.field
                    );
                }
                if let Some(b64) = &p.content_base64
                    && b64.len() > 2 * MAX_BASE64_DECODED_BYTES
                {
                    bail!(
                        "multipart field '{}': content_base64 exceeds maximum size",
                        p.field
                    );
                }
            }
        }
        Ok(())
    }
}

fn is_valid_integrity_or_var(s: &str) -> bool {
    if env_guard::is_single_var(s) {
        return true;
    }
    let Some((alg, b64)) = s.split_once('-') else {
        return false;
    };
    let expected_len = match alg {
        "sha256" => 44,
        "sha384" => 64,
        "sha512" => 88,
        _ => return false,
    };
    b64.len() == expected_len
        && b64
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
}

fn validate_observe_state(state: &BTreeMap<String, serde_json::Value>) -> Result<()> {
    for (var_name, val) in state {
        if var_name.trim().is_empty() {
            bail!("state variable name cannot be empty");
        }
        if val.is_null() {
            bail!(
                "state.{var_name} cannot be null (use a projection descriptor with 'default' or 'omit_if_null: true')"
            );
        }
    }
    Ok(())
}

fn validate_observe_defaults(defaults: &ObserveDefaults, formal: &FormalSpec) -> Result<()> {
    for probe in &defaults.probes {
        if !formal.probes.contains_key(probe) {
            bail!("observe_defaults.probes references unknown probe '{probe}'");
        }
    }
    validate_observe_state(&defaults.state)?;
    Ok(())
}

fn validate_observe(obs: &ObserveSpec, formal: &FormalSpec) -> Result<()> {
    if obs.params.is_some() && obs.action.is_none() {
        bail!("observe.params requires observe.action");
    }
    if let Some(params) = &obs.params
        && !matches!(
            params,
            serde_json::Value::Array(_) | serde_json::Value::Object(_)
        )
    {
        bail!("observe.params must be an array or an object");
    }
    for probe in &obs.probes {
        if !formal.probes.contains_key(probe) {
            bail!("observe.probes references unknown probe '{probe}'");
        }
    }
    validate_observe_state(&obs.state)?;
    let resolved = obs.resolve_with_defaults(formal.observe_defaults.as_ref());
    if resolved.action.is_none() && resolved.state.is_empty() {
        bail!("observe must declare at least action or a non-empty state map");
    }
    Ok(())
}

fn validate_saves(saves: &BTreeMap<String, SaveSpec>, allow_integrity: bool) -> Result<()> {
    for (k, spec) in saves {
        if !VAR_NAME.is_match(k) {
            bail!("save '{k}': invalid variable name (use [A-Za-z_][A-Za-z0-9_]*)");
        }
        match spec {
            SaveSpec::Path(_) => {}
            SaveSpec::Integrity(_) if !allow_integrity => {
                bail!("save '{k}': integrity is only supported on http steps");
            }
            SaveSpec::Integrity(_) => {}
            SaveSpec::Extract(e) => {
                if e.regex.len() > MAX_REGEX_LEN {
                    bail!("save '{k}': regex exceeds {MAX_REGEX_LEN} chars");
                }
                let r =
                    Regex::new(&e.regex).with_context(|| format!("save '{k}': invalid regex"))?;
                if r.captures_len() != 2 {
                    bail!("save '{k}': regex must contain exactly one capture group");
                }
            }
        }
    }
    Ok(())
}

fn step_forges_origin_ip(step: &Step) -> bool {
    let has_ip = |headers: &BTreeMap<String, String>| {
        ORIGIN_IP_HEADERS.iter().any(|h| headers.contains_key(*h))
    };
    match step {
        Step::Http(h) => has_ip(&h.headers),
        Step::HttpConcurrent(s) => s.requests.iter().any(|r| has_ip(&r.headers)),
        Step::WaitUntil(w) => step_forges_origin_ip(&w.step),
        _ => false,
    }
}

fn collect_step_services(step: &Step, out: &mut Vec<String>) {
    match step {
        Step::Http(h) => {
            if let Some(svc) = &h.service {
                out.push(svc.clone());
            }
        }
        Step::HttpConcurrent(s) => {
            for r in &s.requests {
                if let Some(svc) = &r.service {
                    out.push(svc.clone());
                }
            }
        }
        Step::Log(l) => out.push(l.service.clone()),
        Step::Chaos(c) => {
            if let Some(f) = &c.fault {
                f.collect_callback_services(out);
            }
            if let Some(cb) = &c.callback {
                out.push(cb.service.clone());
            }
            for cb in &c.callbacks {
                out.push(cb.service.clone());
            }
        }
        Step::WaitUntil(w) => collect_step_services(&w.step, out),
        _ => {}
    }
}

fn validate_step_against_config(
    step: &Step,
    spec: &ReproductionSpec,
    config: &ProjectConfig,
    forge_origin_ip: bool,
) -> Result<()> {
    let has_provider = |prov: &str| {
        spec.requires.providers.iter().any(|p| p.name == prov)
            || spec.requires.chaos_providers.iter().any(|p| p.name == prov)
            || config.chaos_providers.iter().any(|p| p.name == prov)
    };
    let has_chaos_provider = |prov: &str| {
        spec.requires.chaos_providers.iter().any(|p| p.name == prov)
            || config.chaos_providers.iter().any(|p| p.name == prov)
    };
    let check_req = |r: &HttpRequest, name: &str| -> Result<()> {
        if let Some(svc) = &r.service
            && !config.services.contains_key(svc)
        {
            bail!("step '{name}': unknown service '{svc}'");
        }
        if let Some(prov) = &r.provider
            && !has_provider(prov)
        {
            bail!(
                "step '{name}': provider '{prov}' is not declared in requires.providers, requires.chaos_providers, or config chaos_providers"
            );
        }
        if let Some(persona) = &r.persona {
            let Some(pcfg) = config.personas.get(persona) else {
                bail!("step '{name}': unknown persona '{persona}'");
            };
            if let (Some(req_svc), Some(p_svc)) = (&r.service, &pcfg.service)
                && req_svc != p_svc
            {
                bail!(
                    "step '{name}': persona '{persona}' belongs to service '{p_svc}', not '{req_svc}'"
                );
            }
        }
        for (hk, hv) in &r.headers {
            if !(forge_origin_ip && ORIGIN_IP_HEADERS.contains(&hk.as_str())) {
                env_guard::validate_header(hk, hv, &config.env_guard)
                    .with_context(|| format!("step '{name}'"))?;
            }
        }
        if let Some(basic) = &r.basic
            && (!env_guard::is_synthetic_or_var(&basic.username, &config.env_guard)
                || !env_guard::is_synthetic_or_var(&basic.password, &config.env_guard))
        {
            bail!(
                "step '{name}': basic username and password must use a synthetic prefix or single {{{{var}}}}"
            );
        }
        Ok(())
    };

    match step {
        Step::Http(h) => check_req(&h.as_request(), &h.name),
        Step::HttpConcurrent(s) => {
            for r in &s.requests {
                check_req(r, &s.name)?;
            }
            Ok(())
        }
        Step::Compute(c) => {
            if let Some(hmac) = &c.hmac
                && !env_guard::is_synthetic_or_var(&hmac.secret, &config.env_guard)
            {
                bail!(
                    "step '{}': hmac.secret must use a synthetic prefix or single {{{{var}}}}",
                    c.name
                );
            }
            if let Some(basic) = &c.basic
                && (!env_guard::is_synthetic_or_var(&basic.username, &config.env_guard)
                    || !env_guard::is_synthetic_or_var(&basic.password, &config.env_guard))
            {
                bail!(
                    "step '{}': basic username and password must use a synthetic prefix or single {{{{var}}}}",
                    c.name
                );
            }
            Ok(())
        }
        Step::Log(l) => {
            let Some(svc) = config.services.get(&l.service) else {
                bail!("step '{}': unknown service '{}'", l.name, l.service);
            };
            if svc.log_file.is_none() {
                bail!(
                    "step '{}': service '{}' has no log_file configured",
                    l.name,
                    l.service
                );
            }
            Ok(())
        }
        Step::WaitUntil(w) => validate_step_against_config(&w.step, spec, config, forge_origin_ip),
        Step::Exec(e) => {
            for (k, raw_v) in &e.env {
                // Static env_guard check: substitute `{{...}}` placeholders with safe probes;
                // runtime re-validates the fully interpolated value before spawning.
                let probe_v = if raw_v.contains("{{") {
                    if env_guard::is_address_env(k) {
                        "http://127.0.0.1:1".to_string()
                    } else if env_guard::is_credential_env(k) {
                        let prefix = config
                            .env_guard
                            .synthetic_prefixes
                            .first()
                            .map(String::as_str)
                            .unwrap_or("test-");
                        format!("{prefix}placeholder")
                    } else {
                        "placeholder".to_string()
                    }
                } else {
                    raw_v.clone()
                };
                env_guard::validate_env(EnvOrigin::Env, k, &probe_v, &config.env_guard)
                    .with_context(|| format!("step '{}': exec.env", e.name))?;
            }
            Ok(())
        }
        Step::Dynamodb(d) => {
            if config.aws.is_none() {
                bail!(
                    "step '{}': dynamodb step requires 'aws' configuration in anabasis.yaml",
                    d.name
                );
            }
            Ok(())
        }
        Step::Sqs(s) => {
            if config.aws.is_none() {
                bail!(
                    "step '{}': sqs step requires 'aws' configuration in anabasis.yaml",
                    s.name
                );
            }
            Ok(())
        }
        Step::Chaos(c) => {
            if !has_chaos_provider(&c.provider) {
                bail!(
                    "step '{}': chaos provider '{}' is not declared in requires.chaos_providers or config chaos_providers",
                    c.name,
                    c.provider
                );
            }
            let mut callbacks: Vec<&ChaosCallback> = Vec::new();
            if let Some(f) = &c.fault {
                f.collect_callbacks(&mut callbacks);
            }
            if let Some(cb) = &c.callback {
                callbacks.push(cb);
            }
            for cb in &c.callbacks {
                callbacks.push(cb);
            }
            for cb in callbacks {
                if !config.services.contains_key(&cb.service) {
                    bail!(
                        "step '{}': chaos callback references unknown service '{}'",
                        c.name,
                        cb.service
                    );
                }
                for (hk, hv) in &cb.headers {
                    // Allow runtime `{{request.body.*}}` / `{{call_index}}` templates in non-secret
                    // headers; validate via env_guard with a safe placeholder probe when templated.
                    let probe = if hv.contains("{{") && !env_guard::is_single_var(hv) {
                        if env_guard::is_secret_header(hk) {
                            let prefix = config
                                .env_guard
                                .synthetic_prefixes
                                .first()
                                .map(String::as_str)
                                .unwrap_or("test-");
                            format!("{prefix}placeholder")
                        } else {
                            "placeholder".to_string()
                        }
                    } else {
                        hv.clone()
                    };
                    env_guard::validate_header(hk, &probe, &config.env_guard)
                        .with_context(|| format!("step '{}': chaos callback header", c.name))?;
                }
            }
            Ok(())
        }
        Step::Clock(c) => {
            if config.clock.is_none() {
                bail!(
                    "step '{}': clock step requires 'clock' configuration in anabasis.yaml",
                    c.name
                );
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CASH_OUT_FORMAL_SPEC: &str = r#"
id: cashout-concurrent-debit
title: Concurrent cash-outs never overdraw the wallet and conform to CashOut.tla
source: formal/cash-out/CashOut.tla AvailableNeverNegative
requires:
  services: [public-api]
  env:
    PIX_PROVIDER_ENABLED: "true"
  fixtures:
    - name: funded wallet
      sql: INSERT INTO "AccountWallet" (id, available) VALUES ('w1', 5);
formal:
  spec: formal/cash-out/CashOut.tla
  cfg: formal/cash-out/pix.cfg
  constants:
    InitialBalance: 5
    Amount: 1
    Fee: 1
  hidden: 4
  stutter: true
  limit: 100000
  probes:
    wallet:
      type: sql
      query: SELECT available::int AS available FROM "AccountWallet" WHERE id = 'w1'
    tx:
      type: sql
      query: SELECT status::text AS status FROM "Transaction" WHERE id = '{{tx_id}}'
  initial:
    probes: [wallet]
    state:
      available: { from: probe.wallet.0.available, as: int }
      status: { t1: "NONE", "...": 0 }
steps:
  - type: http
    name: submit cash-out request
    service: public-api
    method: POST
    path: /v1/pix/transfers
    persona: merchantA
    body: { amount: 1 }
    expect:
      status: 201
      body:
        - { path: status, equals: PROCESSING }
        - { path: deletedAt, equals: null }
    save:
      tx_id: id
    observe:
      action: OpenAndDebit
      params: ["t1"]
      probes: [wallet, tx]
      state:
        available: { from: probe.wallet.0.available, as: int }
        status:
          t1: { from: probe.tx.0.status, default: "NONE" }
          "...": 0
  - type: compute
    name: encode webhook basic header
    basic: { username: "qa-hook", password: "qa-password" }
    save: hook_auth
"#;

    #[test]
    fn parses_reproduction_with_formal_block_and_partial_state() {
        let spec = ReproductionSpec::parse_str(CASH_OUT_FORMAL_SPEC).unwrap();
        assert_eq!(spec.id, "cashout-concurrent-debit");
        let formal = spec.formal.as_ref().unwrap();
        assert_eq!(formal.spec, "formal/cash-out/CashOut.tla");
        assert_eq!(formal.hidden, Some(4));
        assert_eq!(formal.stutter, Some(true));
        assert_eq!(formal.probes.len(), 2);
        let init_state = &formal.initial.as_ref().unwrap().state;
        assert!(
            init_state["status"]
                .get(everystate::conform::REST_KEY)
                .is_some()
        );

        // Verify `equals: null` deserialized as Some(Value::Null), not None.
        let Step::Http(http) = &spec.steps[0] else {
            panic!("expected http step");
        };
        assert_eq!(http.expect.body[1].equals, Some(serde_json::Value::Null));
        assert_eq!(
            http.observe.as_ref().unwrap().action.as_deref(),
            Some("OpenAndDebit")
        );
    }

    #[test]
    fn rejects_invalid_formal_and_observe_blocks() {
        // Observe without top-level formal:
        let no_formal = r#"
id: missing-formal
title: Bad observe
source: test
steps:
  - type: sql
    name: check
    query: SELECT 1
    expect: [{ path: 0.x, exists: true }]
    observe:
      action: Step
"#;
        assert!(ReproductionSpec::parse_str(no_formal).is_err());

        // Observe referencing undeclared probe:
        let bad_probe = r#"
id: bad-probe
title: Bad probe
source: test
formal:
  spec: Spec.tla
steps:
  - type: sql
    name: check
    query: SELECT 1
    observe:
      probes: [missing]
      state: { x: 1 }
"#;
        assert!(ReproductionSpec::parse_str(bad_probe).is_err());

        // Observe params without action:
        let params_without_action = r#"
id: bad-params
title: Params without action
source: test
formal:
  spec: Spec.tla
steps:
  - type: sql
    name: check
    query: SELECT 1
    observe:
      params: ["t1"]
      state: { x: 1 }
"#;
        assert!(ReproductionSpec::parse_str(params_without_action).is_err());
    }

    #[test]
    fn rejects_pt_br_aliases_and_unknown_fields() {
        let pt_br = r#"
id: legacy-pt
titulo: Em portugues
fonte: teste
passos: []
"#;
        assert!(ReproductionSpec::parse_str(pt_br).is_err());
    }

    #[test]
    fn validates_cross_references_against_project_config() {
        let cfg = ProjectConfig::parse_str(
            r#"
services:
  public-api: { url: http://127.0.0.1:18080 }
  backoffice-api: { url: http://127.0.0.1:18081 }
personas:
  merchantA:
    service: public-api
    auth: { type: bearer, token: qa-tok }
"#,
        )
        .unwrap();

        let spec = ReproductionSpec::parse_str(CASH_OUT_FORMAL_SPEC).unwrap();
        spec.validate_against_config(&cfg).unwrap();

        // Persona belonging to public-api used on backoffice-api is rejected.
        let wrong_service = CASH_OUT_FORMAL_SPEC
            .replace("services: [public-api]", "services: [backoffice-api]")
            .replace("service: public-api", "service: backoffice-api");
        let spec_wrong = ReproductionSpec::parse_str(&wrong_service).unwrap();
        assert!(spec_wrong.validate_against_config(&cfg).is_err());
    }

    #[test]
    fn enforces_origin_ip_flag_and_concurrent_group_status_subset() {
        let missing_flag = r#"
id: unflagged-ip
title: Uses x-forwarded-for without opt-in
source: test
steps:
  - type: http
    name: send forged ip
    service: public-api
    method: GET
    path: /ping
    headers: { x-forwarded-for: "198.51.100.1" }
    expect: { status: 200 }
"#;
        assert!(ReproductionSpec::parse_str(missing_flag).is_err());

        let bad_group_status = r#"
id: bad-concurrent-group
title: Group status outside outer status
source: test
steps:
  - type: http_concurrent
    name: race
    requests:
      - { service: public-api, method: POST, path: /x }
      - { service: public-api, method: POST, path: /x }
    expect:
      status: { one_of: [201, 409] }
      responses:
        - { status: 500, body: [{ path: err, exists: true }], count: 1 }
"#;
        assert!(ReproductionSpec::parse_str(bad_group_status).is_err());
    }

    #[test]
    fn enforces_env_guard_headers_forged_ip_redis_and_secrets_in_spec() {
        let cfg = ProjectConfig::parse_str(
            r#"
services:
  public-api: { url: http://127.0.0.1:18080 }
env_guard:
  flag_prefix: VERIFY_
  synthetic_prefixes: [qa-, verify-]
"#,
        )
        .unwrap();

        // Valid forged IP (RFC 5737) + valid flag + valid secret header passes.
        let good = r#"
id: valid-forged-ip
title: Valid forged IP and headers
source: test
requires:
  forge_origin_ip: true
  flags: { VERIFY_MODE: "true" }
  env: { PAYMENT_TOKEN: "qa-tok" }
  redis:
    - { key: "cache:1", value: { ok: true }, ttl_s: 30 }
steps:
  - type: http
    name: send
    service: public-api
    method: GET
    path: /ping
    headers:
      x-forwarded-for: "192.0.2.1, 2001:db8::1"
      x-api-key: "verify-key"
    expect: { status: 200 }
"#;
        let spec = ReproductionSpec::parse_str(good).unwrap();
        spec.validate_against_config(&cfg).unwrap();

        // Public IP in x-forwarded-for is rejected even with forge_origin_ip: true.
        let bad_ip = good.replace("192.0.2.1, 2001:db8::1", "8.8.8.8");
        assert!(ReproductionSpec::parse_str(&bad_ip).is_err());

        // Forbidden proxy header (x-forwarded-host) is rejected unconditionally.
        let bad_hdr = good.replace(
            "x-api-key: \"verify-key\"",
            "x-forwarded-host: \"evil.test\"",
        );
        assert!(ReproductionSpec::parse_str(&bad_hdr).is_err());

        // URL inside requires.redis value is rejected.
        let bad_redis = good.replace("{ ok: true }", "{ url: \"http://127.0.0.1:9\" }");
        assert!(ReproductionSpec::parse_str(&bad_redis).is_err());

        // Non-synthetic secret header fails validate_against_config.
        let bad_secret_hdr = good.replace("verify-key", "real-secret-key");
        let spec_bad_hdr = ReproductionSpec::parse_str(&bad_secret_hdr).unwrap();
        assert!(spec_bad_hdr.validate_against_config(&cfg).is_err());

        // Protected env var (DATABASE_URL) fails validate_against_config.
        let bad_env = good.replace(
            "PAYMENT_TOKEN: \"qa-tok\"",
            "DATABASE_URL: \"http://127.0.0.1:1\"",
        );
        let spec_bad_env = ReproductionSpec::parse_str(&bad_env).unwrap();
        assert!(spec_bad_env.validate_against_config(&cfg).is_err());

        // Flag missing flag_prefix fails validate_against_config.
        let bad_flag = good.replace("VERIFY_MODE: \"true\"", "PLAIN_MODE: \"true\"");
        let spec_bad_flag = ReproductionSpec::parse_str(&bad_flag).unwrap();
        assert!(spec_bad_flag.validate_against_config(&cfg).is_err());
    }

    #[test]
    fn parses_and_validates_tags_exec_dynamodb_sqs_and_new_probes() {
        let cfg = ProjectConfig::parse_str(
            r#"
version: 2
containers:
  localstack:
    image: localstack/localstack:3.8.1
    port: 4566
    pull: never
aws:
  endpoint: "{{containers.localstack.url}}"
  region: us-east-1
"#,
        )
        .unwrap();

        let yaml = r#"
id: aws-exec-flow
title: Exec plus DynamoDB and SQS steps with tags and probes
source: v2.1-test
tags: [auctions, smoke_1]
formal:
  spec: WalletLedger.tla
  probes:
    ddb_wallet:
      type: dynamodb
      action: get_item
      table: wallets
      payload:
        Key: { id: { S: "w1" } }
    sqs_depth:
      type: sqs
      queue: auctions.fifo
    cli_state:
      type: exec
      command: node
      args: ["-e", "console.log('{}')"]
steps:
  - type: exec
    name: run vitest suite
    command: node
    args: ["-e", "console.log(JSON.stringify({numPassedTests:2,numFailedTests:0}))"]
    env:
      APP_MODE: test
      LOCAL_ENDPOINT: "{{containers.localstack.url}}"
    parse_json: stdout
    expect:
      exit_code: 0
      json:
        - { path: numPassedTests, gte: 1 }
        - { path: numFailedTests, equals: 0 }
  - type: exec
    name: parse json report file
    command: "echo ok"
    parse_json: { file: "reports/vitest.json" }
    expect:
      json:
        - { path: total, gt: 0 }
  - type: dynamodb
    name: read wallet item
    action: get_item
    table: wallets
    payload:
      Key: { id: { S: "w1" } }
    expect:
      - { path: Item.available, gte: 0 }
  - type: sqs
    name: send fifo event
    action: send_message
    queue: auctions.fifo
    payload:
      MessageBody: '{"event":"bid"}'
      MessageGroupId: auction-1
      MessageDeduplicationId: dedup-1
    expect:
      - { path: MessageId, exists: true }
"#;
        let spec = ReproductionSpec::parse_str(yaml).unwrap();
        spec.validate_against_config(&cfg).unwrap();
        assert_eq!(spec.tags, vec!["auctions", "smoke_1"]);
        assert_eq!(spec.steps.len(), 4);

        // Invalid tag (uppercase) rejected.
        let bad_tag = yaml.replace("auctions", "BadTag");
        assert!(ReproductionSpec::parse_str(&bad_tag).is_err());

        // Duplicate tag rejected.
        let dup_tag = yaml.replace("smoke_1", "auctions");
        assert!(ReproductionSpec::parse_str(&dup_tag).is_err());

        // expect.json without parse_json rejected.
        let bad_exec_json = r#"
id: bad-exec
title: Bad exec json
source: test
steps:
  - type: exec
    name: check
    command: echo hi
    expect:
      json:
        - { path: ok, equals: true }
"#;
        assert!(ReproductionSpec::parse_str(bad_exec_json).is_err());

        // Proxy var in inherit_env rejected.
        let bad_inherit = r#"
id: bad-inherit
title: Proxy inherit rejected
source: test
steps:
  - type: exec
    name: check
    command: echo hi
    inherit_env: [PATH, HTTPS_PROXY]
"#;
        assert!(ReproductionSpec::parse_str(bad_inherit).is_err());

        // DynamoDB step fails validate_against_config when config.aws is absent.
        let no_aws_cfg = ProjectConfig::parse_str(
            "version: 2\nservices:\n  api: { url: http://127.0.0.1:3000 }\n",
        )
        .unwrap();
        assert!(spec.validate_against_config(&no_aws_cfg).is_err());
    }

    #[test]
    fn http_concurrent_counts_accepts_integer_and_numeric_string_keys_and_rejects_invalid() {
        let make_yaml = |counts_yaml: &str| {
            format!(
                r#"
id: concurrent-counts-test
title: Concurrent status counts format test
source: unit-test
steps:
  - type: http_concurrent
    name: race
    requests:
      - service: api
        method: POST
        path: /orders
      - service: api
        method: POST
        path: /orders
    expect:
      status: {{ one_of: [201, 409] }}
      counts:
{counts_yaml}
"#
            )
        };

        // Integer keys
        let int_spec =
            ReproductionSpec::parse_str(&make_yaml("        201: 1\n        409: 1")).unwrap();
        let Step::HttpConcurrent(int_step) = &int_spec.steps[0] else {
            panic!("expected http_concurrent");
        };
        assert_eq!(
            int_step.expect.counts,
            BTreeMap::from([(201u16, 1usize), (409u16, 1usize)])
        );

        // Numeric string keys
        let str_spec =
            ReproductionSpec::parse_str(&make_yaml("        \"201\": 1\n        \"409\": 1"))
                .unwrap();
        let Step::HttpConcurrent(str_step) = &str_spec.steps[0] else {
            panic!("expected http_concurrent");
        };
        assert_eq!(str_step.expect.counts, int_step.expect.counts);

        // Mixed integer + numeric string keys for distinct statuses
        let mixed_spec =
            ReproductionSpec::parse_str(&make_yaml("        201: 1\n        \"409\": 1")).unwrap();
        let Step::HttpConcurrent(mixed_step) = &mixed_spec.steps[0] else {
            panic!("expected http_concurrent");
        };
        assert_eq!(mixed_step.expect.counts, int_step.expect.counts);

        // Invalid keys rejected: non-numeric, signed, out of 100..=599, duplicate int+string
        for bad in [
            "        \"abc\": 1",
            "        \"+201\": 1",
            "        \"99\": 1",
            "        \"600\": 1",
            "        99: 1",
            "        600: 1",
            "        201: 1\n        \"201\": 1",
        ] {
            assert!(
                ReproductionSpec::parse_str(&make_yaml(bad)).is_err(),
                "should reject counts:\n{bad}"
            );
        }
    }

    #[test]
    fn parses_and_validates_chaos_and_clock_steps() {
        let cfg = ProjectConfig::parse_str(
            r#"
version: 2
services:
  app:
    url: http://127.0.0.1:3100
chaos_providers:
  - name: gateway
    env_var: GATEWAY_URL
    routes:
      - method: POST
        path: /pay
        status: 200
        body: { ok: true }
clock:
  kind: file
  path: clock.json
"#,
        )
        .unwrap();

        let yaml = r#"
id: chaos-and-clock-unit
title: Validate chaos and clock schema and default roles
source: unit-test
steps:
  - type: chaos
    name: set 429 fault
    provider: gateway
    action: set_fault
    fault:
      type: status
      status: 429
      body: { error: rate_limited }
    for_calls: 1
  - type: clock
    name: advance 5 minutes
    action:
      advance:
        seconds: 300
  - type: clock
    name: reset clock
    action: reset
  - type: http
    name: call gateway directly
    provider: gateway
    method: POST
    path: /pay
    expect:
      status: 429
  - type: chaos
    name: inspect gateway calls
    provider: gateway
    action: inspect
    expect:
      - { path: count, equals: 1 }
  - type: chaos
    name: deliver duplicate webhook
    provider: gateway
    action: deliver
    callback:
      service: app
      path: /webhooks/pay
      body: { ok: true }
    duplicate: 2
    expect:
      - { path: delivered, equals: 2 }
  - type: chaos
    name: reset gateway
    provider: gateway
    action: reset
    clear_calls: true
"#;
        let spec = ReproductionSpec::parse_str(yaml).unwrap();
        spec.validate_against_config(&cfg).unwrap();

        // Verify role defaults: set_fault/reset/clock -> Setup; inspect & deliver with expect -> Proof.
        assert_eq!(spec.steps[0].role(), Role::Setup);
        assert_eq!(spec.steps[1].role(), Role::Setup);
        assert_eq!(spec.steps[2].role(), Role::Setup);
        assert_eq!(spec.steps[3].role(), Role::Proof);
        assert_eq!(spec.steps[4].role(), Role::Proof);
        assert_eq!(spec.steps[5].role(), Role::Proof);
        assert_eq!(spec.steps[6].role(), Role::Setup);

        // Missing clock config fails validate_against_config.
        let no_clock_cfg = ProjectConfig::parse_str(
            "services:\n  app: { url: http://127.0.0.1:3100 }\nchaos_providers:\n  - name: gateway\n",
        )
        .unwrap();
        assert!(spec.validate_against_config(&no_clock_cfg).is_err());

        // Unknown chaos provider fails validate_against_config.
        let no_gw_cfg = ProjectConfig::parse_str(
            "services:\n  app: { url: http://127.0.0.1:3100 }\nclock:\n  kind: file\n  path: clock.json\n",
        )
        .unwrap();
        assert!(spec.validate_against_config(&no_gw_cfg).is_err());
    }

    #[test]
    fn observe_resolve_with_defaults_inheritance_nested_override_descriptor_replace_and_probe_dedup()
     {
        let defaults: ObserveDefaults = serde_yaml::from_str(
            r#"
probes: [wallet_state, audit_log]
state:
  available:
    from: probe.wallet_state.available
    as: int
    default: 0
    divide_by: 100
  status:
    t1: { from: probe.wallet_state.status.t1 }
    t2: { from: probe.wallet_state.status.t2 }
    "...": 0
  tags: [a, b]
  edge:
    from: CREATED
    to: OPEN
"#,
        )
        .unwrap();

        // 1. Full inheritance (e.g. `initial: {}` or `observe: { action: ..., params: [...] }`).
        let empty_initial = ObserveSpec::default();
        let resolved_initial = empty_initial.resolve_with_defaults(Some(&defaults));
        assert_eq!(resolved_initial.action, None);
        assert_eq!(resolved_initial.params, None);
        assert_eq!(resolved_initial.probes, vec!["wallet_state", "audit_log"]);
        assert_eq!(resolved_initial.state, defaults.state);

        let action_only: ObserveSpec = serde_yaml::from_str(
            r#"
action: OpenAndDebit
params: [t1]
"#,
        )
        .unwrap();
        let resolved_action = action_only.resolve_with_defaults(Some(&defaults));
        assert_eq!(resolved_action.action.as_deref(), Some("OpenAndDebit"));
        assert_eq!(resolved_action.params, Some(serde_json::json!(["t1"])));
        assert_eq!(resolved_action.probes, vec!["wallet_state", "audit_log"]);
        assert_eq!(resolved_action.state, defaults.state);

        // 2. Nested key override + descriptor replacement + array replacement + probe dedup/order.
        let override_obs: ObserveSpec = serde_yaml::from_str(
            r#"
action: Approve
params: [t1]
probes: [audit_log, extra_probe, wallet_state]
state:
  available:
    from: step.available
    as: int
  status:
    t1: "APPROVED"
  tags: [c]
  edge:
    to: CLOSED
  extra_var: 99
"#,
        )
        .unwrap();
        let resolved = override_obs.resolve_with_defaults(Some(&defaults));
        assert_eq!(
            resolved.probes,
            vec!["wallet_state", "audit_log", "extra_probe"]
        );
        // Descriptor leaf was replaced wholesale (stale `default` / `divide_by` NOT leaked).
        assert_eq!(
            resolved.state["available"],
            serde_json::json!({ "from": "step.available", "as": "int" })
        );
        // Nested plain map merged key-by-key: only `status.t1` changed; `t2` and `"..."` intact.
        assert_eq!(
            resolved.state["status"],
            serde_json::json!({
                "t1": "APPROVED",
                "t2": { "from": "probe.wallet_state.status.t2" },
                "...": 0
            })
        );
        // Arrays are replaced rather than concatenated.
        assert_eq!(resolved.state["tags"], serde_json::json!(["c"]));
        // Non-descriptor map with literal `from` key merges cleanly.
        assert_eq!(
            resolved.state["edge"],
            serde_json::json!({ "from": "CREATED", "to": "CLOSED" })
        );
        assert_eq!(resolved.state["extra_var"], serde_json::json!(99));

        // 3. Descriptor replacing an entire default map.
        let map_to_desc: ObserveSpec = serde_yaml::from_str(
            r#"
state:
  status:
    from: probe.wallet_state.status
"#,
        )
        .unwrap();
        let resolved_desc = map_to_desc.resolve_with_defaults(Some(&defaults));
        assert_eq!(
            resolved_desc.state["status"],
            serde_json::json!({ "from": "probe.wallet_state.status" })
        );

        // 4. `None` defaults returns an exact clone.
        assert_eq!(override_obs.resolve_with_defaults(None), override_obs);

        // 5. `compact_against_defaults` preserves exact resolved semantics.
        for sample in [&empty_initial, &action_only, &override_obs, &map_to_desc] {
            let compacted = sample.compact_against_defaults(&defaults);
            assert_eq!(
                compacted.resolve_with_defaults(Some(&defaults)),
                sample.resolve_with_defaults(Some(&defaults))
            );
        }
        // Full redundant copy compacts probes and state to empty.
        let redundant = ObserveSpec {
            action: Some("Approve".to_string()),
            params: Some(serde_json::json!(["t1"])),
            probes: defaults.probes.clone(),
            state: defaults.state.clone(),
        };
        let compacted_redundant = redundant.compact_against_defaults(&defaults);
        assert!(compacted_redundant.probes.is_empty());
        assert!(compacted_redundant.state.is_empty());
        assert_eq!(compacted_redundant.action.as_deref(), Some("Approve"));
        assert_eq!(
            compacted_redundant.resolve_with_defaults(Some(&defaults)),
            redundant.resolve_with_defaults(Some(&defaults))
        );
    }

    #[test]
    fn validates_observe_defaults_and_rejects_invalid_combinations() {
        // Valid DRY spec with `observe_defaults`, `initial: {}`, and concise step observes.
        let valid_yaml = r#"
id: dry-wallet
title: DRY formal spec using observe_defaults
source: unit-test
formal:
  spec: WalletLedger.tla
  probes:
    wallet_state:
      type: http
      service: wallet
      method: GET
      path: /state
  observe_defaults:
    probes: [wallet_state]
    state:
      available: { from: probe.wallet_state.available, as: int }
      status: { t1: { from: probe.wallet_state.status.t1 }, "...": 0 }
  initial: {}
steps:
  - type: http
    name: open
    service: wallet
    method: POST
    path: /tx/open
    expect: { status: 200 }
    observe:
      action: OpenAndDebit
      params: [t1]
  - type: http
    name: check-state-only
    service: wallet
    method: GET
    path: /state
    expect: { status: 200 }
    observe: {}
"#;
        let spec = ReproductionSpec::parse_str(valid_yaml).unwrap();
        let formal = spec.formal.as_ref().unwrap();
        let init_resolved = formal.resolve_observe(formal.initial.as_ref().unwrap());
        assert_eq!(init_resolved.probes, vec!["wallet_state"]);
        assert!(init_resolved.state.contains_key("available"));

        // Reject unknown probe in `observe_defaults.probes`.
        let unknown_default_probe = valid_yaml.replace("probes: [wallet_state]", "probes: [ghost]");
        let err = ReproductionSpec::parse_str(&unknown_default_probe).unwrap_err();
        assert!(
            format!("{err:#}").contains("unknown probe 'ghost'"),
            "unexpected error: {err:#}"
        );

        // Reject `observe: {}` when no `observe_defaults` is declared.
        let empty_obs_no_defaults = r#"
id: empty-obs
title: Empty observe without defaults
source: unit-test
formal:
  spec: WalletLedger.tla
steps:
  - type: http
    name: open
    service: wallet
    method: POST
    path: /tx/open
    expect: { status: 200 }
    observe: {}
"#;
        assert!(ReproductionSpec::parse_str(empty_obs_no_defaults).is_err());

        // Reject `initial: {}` when `observe_defaults` declares only `probes` (no state).
        let probes_only_defaults = r#"
id: probes-only-defaults
title: Empty initial with probes-only defaults
source: unit-test
formal:
  spec: WalletLedger.tla
  probes:
    wallet_state:
      type: http
      service: wallet
      method: GET
      path: /state
  observe_defaults:
    probes: [wallet_state]
  initial: {}
steps:
  - type: http
    name: open
    service: wallet
    method: POST
    path: /tx/open
    expect: { status: 200 }
"#;
        assert!(ReproductionSpec::parse_str(probes_only_defaults).is_err());

        // Reject `null` literal inside `observe_defaults.state`.
        let null_default_state = valid_yaml.replace(
            "available: { from: probe.wallet_state.available, as: int }",
            "available: null",
        );
        assert!(ReproductionSpec::parse_str(&null_default_state).is_err());

        // Reject unknown field inside `observe_defaults` (`deny_unknown_fields`).
        let unknown_field = valid_yaml.replace(
            "  observe_defaults:\n    probes: [wallet_state]",
            "  observe_defaults:\n    action: NotAllowed\n    probes: [wallet_state]",
        );
        assert!(ReproductionSpec::parse_str(&unknown_field).is_err());
    }
}
