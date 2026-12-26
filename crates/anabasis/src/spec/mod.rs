//! Reproduction YAML and `formal:` specification schema, loader, and validator.
//!
//! All field names are English-only with `#[serde(deny_unknown_fields)]`.
//! See `docs/contract.md` (Sections 4 and 5) for the full contract.

mod actor;
mod conditions;
mod formal;
mod sql;
mod steps;
mod validate;
mod validate_steps;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::sync::LazyLock;

use anyhow::{Context, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::chaos::ChaosProviderConfig;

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

pub use actor::Actor;
pub use conditions::{
    Condition, ExtractSave, Includes, IntegritySave, Occurrences, Operator, SaveSpec, SriAlgorithm,
    WholeSave,
};
pub use formal::{
    BurstAction, DynamodbReadAction, FormalMode, FormalProbe, FormalSpec, ObserveDefaults,
    ObserveSpec,
};
pub(crate) use formal::{
    deep_merge_state_value, is_projection_descriptor, refusal_statuses, validate_refused,
};
pub(crate) use sql::first_mysql_word;
pub use sql::{count_mysql_statements, count_sql_statements};
pub(crate) use steps::status_list;
pub use steps::{
    Act, BasicAuth, BytesFormat, ChaosAction, ChaosStep, ClockAction, ClockStep, ComputeStep,
    DynamodbAction, DynamodbStep, ExecExpect, ExecJsonSource, ExecStep, HmacAlgorithm, HmacSpec,
    HttpConcurrentExpect, HttpConcurrentStep, HttpExpect, HttpMethod, HttpRequest, HttpStep,
    LogStep, LookStep, MultipartPart, ProviderStep, RawExpect, RedisHset, RedisSet, RedisStep,
    RedisWriteStep, ResponseGroup, Role, SendStep, SleepStep, SqlStep, SqlWriteStep, SqsAction,
    SqsStep, StatusExpect, StatusOneOf, Step, TotpSpec, WaitUntilStep, default_exec_inherit_env,
};
pub(crate) use validate::{nothing_read, reads_something, step_forges_origin_ip, takes_a_value};

pub(super) static VAR_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").unwrap());
pub(super) static PROVIDER_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9-]{0,63}$").unwrap());
pub(super) static HEADER_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9-]{0,63}$").unwrap());
pub(super) static QUEUE_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9-]{1,64}$").unwrap());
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
    /// Ask for a brand-new environment even when `lifecycle.reuse_environment` is on:
    /// the spec never runs on a reused one and nothing reuses its environment afterwards.
    #[serde(default)]
    pub fresh_environment: bool,
    /// `http_rate_limit.clear` does nothing in this spec, which waits for the limit.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keep_rate_limit: bool,
    /// What stands for the providers of a flow file. No YAML has it.
    #[serde(skip)]
    pub stand_ins: Vec<crate::stand_in::StandIn>,
}

impl Requires {
    /// Adds what the file of a `setup('...')` has, a YAML with only a `requires`.
    pub(crate) fn add_setup(&mut self, from: &std::path::Path) -> Result<()> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Setup {
            requires: Requires,
        }
        let text = std::fs::read_to_string(from)
            .with_context(|| format!("failed to read '{}'", from.display()))?;
        let setup: Setup = serde_yaml::from_str(&text)
            .with_context(|| format!("'{}' is not a setup", from.display()))?;
        let more = setup.requires;
        self.services.extend(more.services);
        self.flags.extend(more.flags);
        self.env.extend(more.env);
        self.providers.extend(more.providers);
        self.chaos_providers.extend(more.chaos_providers);
        self.redis.extend(more.redis);
        self.fixtures.extend(more.fixtures);
        self.forge_origin_ip |= more.forge_origin_ip;
        self.fresh_environment |= more.fresh_environment;
        self.keep_rate_limit |= more.keep_rate_limit;
        Ok(())
    }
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
