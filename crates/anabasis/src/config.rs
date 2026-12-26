//! Project configuration (`anabasis.yaml`) schema, loader, and strict validator.
//!
//! Supports two tiers:
//! - **Level 1 (plug-and-play):** `services`, optional `database`/`redis`/`reset`,
//!   `personas`, `env_guard`.
//! - **Level 2 (full):** `repo`, `workdir`, `slots`, `lifecycle` hooks, `mutant` policy.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::LazyLock;

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::chaos::{self, ChaosProviderConfig};
use crate::env_guard;
use crate::mysql_db;
use crate::spec::HttpMethod;

pub const CONFIG_VERSION: u32 = 2;
pub const MAX_SLOTS_LIMIT: u8 = 16;
pub const MAX_PROVIDERS_LIMIT: usize = 16;
pub const MAX_PATCH_BYTES_DEFAULT: usize = 256 * 1024;
pub const MAX_PATCH_BYTES_LIMIT: usize = 1024 * 1024;
pub const DEFAULT_DEAD_PROXY: &str = "http://127.0.0.1:9";

static SERVICE_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9-]{0,63}$").unwrap());
static CONTAINER_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9_-]{0,63}$").unwrap());
static COMPOSE_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9_-]{0,47}$").unwrap());
static PERSONA_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z][A-Za-z0-9_-]{0,63}$").unwrap());
static PORT_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9_-]{0,63}$").unwrap());
static ENV_NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Z][A-Z0-9_]{0,63}$").unwrap());

/// Root configuration loaded from `anabasis.yaml`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProjectConfig {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub services: BTreeMap<String, ServiceConfig>,
    #[serde(default)]
    pub containers: BTreeMap<String, ContainerConfig>,
    #[serde(default)]
    pub compose: Option<ComposeConfig>,
    #[serde(default)]
    pub aws: Option<AwsConfig>,
    #[serde(default)]
    pub database: Option<DatabaseConfig>,
    #[serde(default)]
    pub redis: Option<RedisConfig>,
    #[serde(default)]
    pub reset: Option<String>,
    #[serde(default)]
    pub personas: BTreeMap<String, PersonaConfig>,
    #[serde(default)]
    pub env_guard: EnvGuardConfig,
    #[serde(default)]
    pub http_delay_ms: u64,
    #[serde(default)]
    pub http_rate_limit: Option<HttpRateLimit>,
    #[serde(default)]
    pub providers: ProvidersConfig,
    #[serde(default)]
    pub chaos_providers: Vec<ChaosProviderConfig>,
    #[serde(default)]
    pub clock: Option<ClockConfig>,
    #[serde(default)]
    pub formal: FormalDefaults,

    // Level 2 fields
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default = "default_workdir")]
    pub workdir: String,
    #[serde(default)]
    pub slots: Option<SlotsConfig>,
    #[serde(default)]
    pub lifecycle: Option<LifecycleConfig>,
    #[serde(default)]
    pub mutant: MutantPolicy,
}

fn default_version() -> u32 {
    CONFIG_VERSION
}

fn default_workdir() -> String {
    ".anabasis".to_string()
}

/// The rate limit of the services, which anabasis keeps to instead of being refused with a 429: at
/// most `max` requests to one route in any `per_ms`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HttpRateLimit {
    pub max: u32,
    pub per_ms: u64,
    /// Where the services count, to delete there what a wait would have outlived instead of waiting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clear: Option<ClearRateLimit>,
}

/// The keys of the limiter of the services, and of nothing else.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ClearRateLimit {
    /// A pattern of the Redis of the config, e.g. `throttle:*`.
    pub redis: String,
}

impl ClearRateLimit {
    /// A limiter names its keys after a route or an address, so more is taken here than in the keys
    /// that a spec writes. What Redis reads as more than a letter is only `*`.
    fn is_valid(&self) -> bool {
        let pattern = &self.redis;
        pattern.len() <= 200
            && pattern.find('*').is_some_and(|at| at > 0)
            && pattern
                .bytes()
                .all(|b| b.is_ascii_graphic() && !br"?[]\".contains(&b))
    }
}

/// Configuration for one backend service target.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ServiceConfig {
    /// Already-running service URL (Level 1), e.g. `http://127.0.0.1:3000`.
    #[serde(default)]
    pub url: Option<String>,
    /// Command to start the service (Level 1 managed process).
    #[serde(default)]
    pub start: Option<String>,
    /// Optional stop command; otherwise signals the managed process group.
    #[serde(default)]
    pub stop: Option<String>,
    /// Base loopback TCP port (shifted by slot offset in Level 2).
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub healthcheck: Option<HealthcheckConfig>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Path template read by `log` steps.
    #[serde(default)]
    pub log_file: Option<String>,
    /// Path template to PID file used for process env / dead-proxy checks.
    #[serde(default)]
    pub pid_file: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HealthcheckConfig {
    pub path: String,
    #[serde(default = "default_health_status")]
    pub status: u16,
    #[serde(default = "default_health_timeout_s")]
    pub timeout_s: u64,
    #[serde(default = "default_health_interval_ms")]
    pub interval_ms: u64,
}

fn default_health_status() -> u16 {
    200
}

fn default_health_timeout_s() -> u64 {
    30
}

fn default_health_interval_ms() -> u64 {
    500
}

/// Image pull policy passed to `docker run --pull=<policy>`.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PullPolicy {
    #[default]
    Missing,
    Never,
    Always,
}

impl PullPolicy {
    pub fn as_docker_arg(self) -> &'static str {
        match self {
            PullPolicy::Missing => "missing",
            PullPolicy::Never => "never",
            PullPolicy::Always => "always",
        }
    }
}

/// Named port mapping on a managed container (bound strictly to `127.0.0.1`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ContainerPortMap {
    /// Base loopback host port (shifted by slot offset in Level 2).
    pub port: u16,
    /// Target port inside the container (defaults to `port`).
    #[serde(default)]
    pub container_port: Option<u16>,
}

/// Lifetime scope of a managed container.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ContainerScope {
    /// Start a fresh container for every spec run and remove it when the run ends (default).
    #[default]
    Run,
    /// Start once per suite worker/slot, reuse across specs in the suite (re-running `setup`
    /// with each spec's fresh `{{random_uuid}}`), and remove via `Drop` when the worker exits.
    Suite,
}

/// Isolated Docker container managed per run/slot (`anabasis.managed=true`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ContainerConfig {
    pub image: String,
    /// Base host loopback port (`127.0.0.1:<port>:<container_port>`).
    #[serde(default)]
    pub port: Option<u16>,
    /// Container port for primary `port` (defaults to `port`).
    #[serde(default)]
    pub container_port: Option<u16>,
    /// Optional additional named loopback port mappings.
    #[serde(default)]
    pub ports: BTreeMap<String, ContainerPortMap>,
    /// Environment variables passed to `docker run` (supports `{{...}}` templates).
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Image pull policy (`missing` default, `never` for offline images, or `always`).
    #[serde(default)]
    pub pull: PullPolicy,
    /// Container lifetime scope (`run` default, or `suite` reused per worker/slot).
    #[serde(default)]
    pub scope: ContainerScope,
    /// Optional loopback HTTP healthcheck before running `setup` or steps.
    #[serde(default)]
    pub healthcheck: Option<HealthcheckConfig>,
    /// Wait for TCP readiness on `127.0.0.1:<port>` when `healthcheck` is omitted (default `true`).
    #[serde(default = "default_true")]
    pub tcp_ready: bool,
    /// Optional setup command executed once the container is ready.
    #[serde(default)]
    pub setup: Option<HookSpec>,
}

/// Managed Docker Compose stack isolated per slot/run.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ComposeConfig {
    pub file: String,
    #[serde(default)]
    pub services: Vec<String>,
    #[serde(default)]
    pub project_prefix: Option<String>,
    #[serde(default = "default_true")]
    pub down_volumes: bool,
}

/// AWS/LocalStack configuration for native `dynamodb` and `sqs` steps and formal probes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AwsConfig {
    /// Endpoint URL (supports `{{containers.<name>.url}}`; loopback-only by default).
    pub endpoint: String,
    #[serde(default = "default_aws_region")]
    pub region: String,
    #[serde(default = "default_aws_test_cred")]
    pub access_key_id: String,
    #[serde(default = "default_aws_test_cred")]
    pub secret_access_key: String,
    /// Optional prefix prepended to DynamoDB table names (supports `{{random_uuid}}`, `{{run_id}}`, `{{slot}}`).
    #[serde(default)]
    pub table_prefix: Option<String>,
}

fn default_aws_region() -> String {
    "us-east-1".to_string()
}

fn default_aws_test_cred() -> String {
    "test".to_string()
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DatabaseKind {
    #[default]
    Postgres,
    /// 5.7 or later.
    Mysql,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DatabaseConfig {
    #[serde(default)]
    pub kind: DatabaseKind,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub admin_url: Option<String>,
    #[serde(default = "default_loopback_host")]
    pub host: String,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub database: Option<String>,
    #[serde(default)]
    pub template: Option<String>,
    #[serde(default)]
    pub role: Option<DatabaseRole>,
    #[serde(default = "default_schema")]
    pub schema: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DatabaseRole {
    pub name: String,
    pub password: String,
}

fn default_loopback_host() -> String {
    "127.0.0.1".to_string()
}

fn default_schema() -> String {
    "public".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RedisConfig {
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default = "default_loopback_host")]
    pub host: String,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default = "default_true")]
    pub flush_on_reset: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PersonaConfig {
    /// Optional service affinity for validation and login dispatch.
    #[serde(default)]
    pub service: Option<String>,
    pub auth: PersonaAuth,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum PersonaAuth {
    HttpLogin {
        #[serde(default)]
        service: Option<String>,
        #[serde(default = "default_post_method")]
        method: HttpMethod,
        path: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
        #[serde(default)]
        body: Option<serde_json::Value>,
        #[serde(default)]
        credentials_file: Option<String>,
        token_path: String,
        #[serde(default = "default_auth_header")]
        header: String,
        #[serde(default = "default_bearer_prefix")]
        prefix: String,
        #[serde(default = "default_health_status")]
        expect_status: u16,
    },
    StaticHeader {
        #[serde(default = "default_auth_header")]
        header: String,
        value: String,
    },
    Bearer {
        token: String,
    },
    Basic {
        username: String,
        password: String,
    },
    Script {
        command: String,
        #[serde(default = "default_auth_header")]
        header: String,
        #[serde(default = "default_bearer_prefix")]
        prefix: String,
    },
}

fn default_post_method() -> HttpMethod {
    HttpMethod::Post
}

fn default_auth_header() -> String {
    "authorization".to_string()
}

fn default_bearer_prefix() -> String {
    "Bearer ".to_string()
}

/// Environment & network safety policy.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct EnvGuardConfig {
    #[serde(default = "default_dead_proxy")]
    pub dead_proxy: Option<String>,
    #[serde(default = "default_synthetic_prefixes")]
    pub synthetic_prefixes: Vec<String>,
    #[serde(default = "default_synthetic_literals")]
    pub synthetic_literals: Vec<String>,
    #[serde(default)]
    pub flag_prefix: Option<String>,
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub deny: Vec<String>,
    #[serde(default)]
    pub allow_non_loopback_services: bool,
    /// Whether `MYSQL_*` is of the infrastructure, because the database is a MySQL.
    #[serde(skip)]
    pub protects_mysql: bool,
}

impl Default for EnvGuardConfig {
    fn default() -> Self {
        Self {
            dead_proxy: default_dead_proxy(),
            synthetic_prefixes: default_synthetic_prefixes(),
            synthetic_literals: default_synthetic_literals(),
            flag_prefix: None,
            allow: Vec::new(),
            deny: Vec::new(),
            allow_non_loopback_services: false,
            protects_mysql: false,
        }
    }
}

fn default_dead_proxy() -> Option<String> {
    Some(DEFAULT_DEAD_PROXY.to_string())
}

fn default_synthetic_prefixes() -> Vec<String> {
    vec![
        "qa-".to_string(),
        "verify-".to_string(),
        "test-".to_string(),
    ]
}

fn default_synthetic_literals() -> Vec<String> {
    vec!["local".to_string(), "test".to_string()]
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProvidersConfig {
    #[serde(default = "default_provider_search_paths")]
    pub search_paths: Vec<String>,
    #[serde(default = "default_provider_port_base")]
    pub port_base: u16,
    #[serde(default = "default_provider_max")]
    pub max_per_run: usize,
    #[serde(default = "default_provider_runtime")]
    pub runtime: String,
}

impl Default for ProvidersConfig {
    fn default() -> Self {
        Self {
            search_paths: default_provider_search_paths(),
            port_base: default_provider_port_base(),
            max_per_run: default_provider_max(),
            runtime: default_provider_runtime(),
        }
    }
}

fn default_provider_search_paths() -> Vec<String> {
    vec!["providers".to_string()]
}

fn default_provider_port_base() -> u16 {
    59993
}

fn default_provider_max() -> usize {
    6
}

fn default_provider_runtime() -> String {
    "node".to_string()
}

/// Virtual clock backend kind configured under `clock:` in `anabasis.yaml`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ClockKind {
    /// Drives a loopback HTTP dev-clock endpoint (e.g. `POST /dev/clock`, `DELETE /dev/clock`).
    Http,
    /// Writes `{"now_ms": ..., "offset_s": ...}` atomically to a relative JSON file inside worktree/workdir.
    File,
}

/// Optional single authentication/control header sent to an HTTP virtual clock endpoint.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ClockHeader {
    pub name: String,
    pub value: String,
}

/// Virtual clock control configuration (`clock:` in `anabasis.yaml`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ClockConfig {
    pub kind: ClockKind,
    /// Declared service name for `kind: http` (mutually exclusive with `url`).
    #[serde(default)]
    pub service: Option<String>,
    /// Explicit loopback base URL for `kind: http` (mutually exclusive with `service`).
    #[serde(default)]
    pub url: Option<String>,
    /// Endpoint path for `kind: http` (defaults to `"/dev/clock"`), or relative JSON
    /// file path inside worktree/workdir (required for `kind: file`).
    #[serde(default)]
    pub path: Option<String>,
    /// HTTP method used for `advance` and `set` actions (default `POST`, `kind: http` only).
    #[serde(default = "default_post_method")]
    pub method: HttpMethod,
    /// HTTP method used for `reset` action (default `DELETE`, `kind: http` only).
    #[serde(default = "default_delete_method")]
    pub reset_method: HttpMethod,
    /// Optional single control header sent on `kind: http` clock requests.
    #[serde(default)]
    pub header: Option<ClockHeader>,
    /// Optional map of control headers sent on `kind: http` clock requests.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
}

fn default_delete_method() -> HttpMethod {
    HttpMethod::Delete
}

impl ClockConfig {
    /// Resolved HTTP path (defaults to `"/dev/clock"` when omitted).
    pub fn http_path(&self) -> &str {
        self.path.as_deref().unwrap_or("/dev/clock")
    }
}

/// Level 2 concurrent slot allocation and port offset rules.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SlotsConfig {
    #[serde(default = "default_slots_count")]
    pub default: u8,
    #[serde(default = "default_slots_max")]
    pub max: u8,
    #[serde(default)]
    pub port_offset: PortOffset,
    #[serde(default)]
    pub ports: BTreeMap<String, u16>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

fn default_slots_count() -> u8 {
    1
}

fn default_slots_max() -> u8 {
    8
}

/// Formula for slot port shifting: slot 0 -> 0; slot n >= 1 -> `base + step * n`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PortOffset {
    #[serde(default = "default_offset_base")]
    pub base: u16,
    #[serde(default = "default_offset_step")]
    pub step: u16,
}

impl Default for PortOffset {
    fn default() -> Self {
        Self {
            base: default_offset_base(),
            step: default_offset_step(),
        }
    }
}

fn default_offset_base() -> u16 {
    2000
}

fn default_offset_step() -> u16 {
    100
}

impl PortOffset {
    /// Computes the additive offset for `slot`, returning an error on `u16` overflow.
    pub fn offset(self, slot: u8) -> Result<u16> {
        if slot == 0 {
            return Ok(0);
        }
        let scaled = self
            .step
            .checked_mul(u16::from(slot))
            .ok_or_else(|| anyhow::anyhow!("slot {slot} port offset overflows u16"))?;
        self.base
            .checked_add(scaled)
            .ok_or_else(|| anyhow::anyhow!("slot {slot} port offset overflows u16"))
    }
}

/// Level 2 parameterized lifecycle hooks.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LifecycleConfig {
    #[serde(default)]
    pub prepare: Option<HookSpec>,
    #[serde(default)]
    pub build: Option<HookSpec>,
    #[serde(default)]
    pub template: Option<HookSpec>,
    #[serde(default)]
    pub up: Option<HookSpec>,
    #[serde(default)]
    pub down: Option<HookSpec>,
    #[serde(default)]
    pub reset: Option<HookSpec>,
    /// Runs instead of `reset` when the services were kept from the run before
    /// (`reuse_environment`): it empties what the services are still connected to, and leaves
    /// it running. `up` does not run after it, so nothing would bring back what it removes.
    #[serde(default)]
    pub reset_reused: Option<HookSpec>,
    #[serde(default)]
    pub teardown: Option<HookSpec>,
    /// Keep services up between consecutive runs that ask for exactly the same environment
    /// (services, env, flags, providers): the specs of a folder, the schedules of an
    /// `interleave`, and the runs of `explore`. Database, Redis, service logs, and fake
    /// providers still go back to clean between runs; process memory and caches inside the
    /// services do not. Off by default. A spec can opt out with
    /// `requires.fresh_environment: true`. `pair` and `mutant` never reuse.
    #[serde(default)]
    pub reuse_environment: bool,
    /// Longest total wait, in seconds, when a transient environment error (port still in
    /// use, slow service) is retried before giving up. Default 20; `0` disables retries.
    #[serde(default)]
    pub transient_retry_s: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum HookSpec {
    Command(String),
    Detailed(HookDetail),
}

impl HookSpec {
    pub fn command(&self) -> &str {
        match self {
            HookSpec::Command(cmd) => cmd,
            HookSpec::Detailed(d) => &d.command,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HookDetail {
    pub command: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub timeout_s: Option<u64>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// Policy governing mutant diff validation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MutantPolicy {
    #[serde(default)]
    pub allow_paths: Vec<String>,
    #[serde(default)]
    pub deny_paths: Vec<String>,
    #[serde(default = "default_forbidden_added_patterns")]
    pub forbidden_added_patterns: Vec<String>,
    #[serde(default = "default_max_patch_bytes")]
    pub max_patch_bytes: usize,
    #[serde(default = "default_true")]
    pub verify_clean_worktree: bool,
    /// Relative paths (e.g. `node_modules`, `dist`) copied from the clean worktree into the
    /// mutant worktree using CoW reflinks when present and not touched by the mutant patch.
    #[serde(default)]
    pub copy_from_clean: Vec<String>,
}

impl Default for MutantPolicy {
    fn default() -> Self {
        Self {
            allow_paths: Vec::new(),
            deny_paths: Vec::new(),
            forbidden_added_patterns: default_forbidden_added_patterns(),
            max_patch_bytes: default_max_patch_bytes(),
            verify_clean_worktree: true,
            copy_from_clean: Vec::new(),
        }
    }
}

fn default_forbidden_added_patterns() -> Vec<String> {
    [
        r"\bimport\b",
        r"\brequire\s*\(",
        r"process\.env",
        r"://",
        r"child_process",
        r"\beval\s*\(",
        r"\bFunction\s*\(",
        r"\bmacro\b",
        r"\bBun\.",
        r"\bDeno\.",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

fn default_max_patch_bytes() -> usize {
    MAX_PATCH_BYTES_DEFAULT
}

/// Project-level defaults for TLA+ formal conformance checking.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FormalDefaults {
    #[serde(default)]
    pub library_paths: Vec<String>,
    /// `formal.hidden` of the specs that do not set it. Above 0, each of them
    /// has to list its `formal.hidden_actions`.
    #[serde(default)]
    pub default_hidden: u32,
    #[serde(default = "default_true")]
    pub default_stutter: bool,
    #[serde(default = "default_formal_limit")]
    pub default_limit: usize,
    /// TLA+ specs (`formal.spec` of the reproduction specs) whose model weighs more: an error there
    /// costs more. The uncovered actions of a marked model rank higher in `uncovered_by_risk`.
    /// Nothing else changes. Each has to be a file the project can find.
    #[serde(default)]
    pub priority_models: Vec<String>,
}

impl Default for FormalDefaults {
    fn default() -> Self {
        Self {
            library_paths: Vec::new(),
            default_hidden: 0,
            default_stutter: true,
            default_limit: default_formal_limit(),
            priority_models: Vec::new(),
        }
    }
}

fn default_formal_limit() -> usize {
    100_000
}

impl ProjectConfig {
    /// Reads and validates an `anabasis.yaml` file from disk.
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read config {}", path.display()))?;
        Self::parse_str(&text).with_context(|| format!("invalid config in {}", path.display()))
    }

    /// Parses and validates an `anabasis.yaml` document from a string.
    pub fn parse_str(yaml: &str) -> Result<Self> {
        let mut cfg: Self = serde_yaml::from_str(yaml).context("failed to parse anabasis.yaml")?;
        // As `POSTGRES*` and `PG*`, which always are.
        cfg.env_guard.protects_mysql = cfg.database_kind() == DatabaseKind::Mysql;
        cfg.validate()?;
        Ok(cfg)
    }

    /// The database whose SQL the specs have.
    pub fn database_kind(&self) -> DatabaseKind {
        self.database.as_ref().map(|db| db.kind).unwrap_or_default()
    }

    /// Returns `true` when Level 2 features (repo, slots, or lifecycle hooks) are configured.
    pub fn is_level2(&self) -> bool {
        self.repo.is_some() || self.slots.is_some() || self.lifecycle.is_some()
    }

    /// Whether anabasis starts the process of `service` itself, and not a hook or somebody else.
    pub(crate) fn starts(&self, service: &str) -> bool {
        let by_hook = (self.lifecycle.as_ref()).is_some_and(|hooks| hooks.up.is_some());
        !by_hook && (self.services.get(service)).is_some_and(|service| service.start.is_some())
    }

    /// Computes the resolved port for `base_port` in `slot`.
    pub fn slot_port(&self, base_port: u16, slot: u8) -> Result<u16> {
        let offset = match &self.slots {
            Some(s) => s.port_offset.offset(slot)?,
            None if slot == 0 => 0,
            None => PortOffset::default().offset(slot)?,
        };
        base_port
            .checked_add(offset)
            .ok_or_else(|| anyhow::anyhow!("port {base_port} + offset {offset} overflows u16"))
    }

    /// Strict structural and coherence validation of the configuration.
    pub fn validate(&self) -> Result<()> {
        if self.version != CONFIG_VERSION {
            bail!(
                "unsupported config version {} (expected {CONFIG_VERSION})",
                self.version
            );
        }
        if self.workdir.trim().is_empty() {
            bail!("workdir cannot be empty");
        }
        if let Some(repo) = &self.repo
            && repo.trim().is_empty()
        {
            bail!("repo cannot be empty");
        }
        if let Some(reset) = &self.reset
            && reset.trim().is_empty()
        {
            bail!("reset command cannot be empty");
        }

        if let Some(limit) = &self.http_rate_limit
            && (limit.max == 0 || !(1..=60_000).contains(&limit.per_ms))
        {
            bail!("http_rate_limit: 'max' must be at least 1 and 'per_ms' in 1..=60000");
        }
        if let Some(clear) = self.http_rate_limit.as_ref().and_then(|l| l.clear.as_ref()) {
            if !clear.is_valid() {
                bail!(
                    "http_rate_limit.clear.redis '{}' must begin with the fixed part of the keys of the limiter and have a `*`, e.g. 'throttle:*': up to 200 visible ASCII characters, without `?`, `[`, `]` or `\\`",
                    clear.redis
                );
            }
            if self.redis.is_none() {
                bail!(
                    "http_rate_limit.clear.redis needs `redis`, which says where the services count"
                );
            }
        }

        self.validate_env_guard()?;
        self.validate_services()?;
        self.validate_containers()?;
        self.validate_compose()?;
        self.validate_aws()?;
        self.validate_database()?;
        self.validate_redis()?;
        self.validate_personas()?;
        self.validate_providers()?;
        self.validate_chaos_providers()?;
        self.validate_clock()?;
        self.validate_lifecycle()?;
        self.validate_slots_and_ports()?;
        self.validate_mutant()?;
        self.validate_formal()?;
        Ok(())
    }

    fn validate_env_guard(&self) -> Result<()> {
        if let Some(proxy) = &self.env_guard.dead_proxy
            && !proxy.is_empty()
            && !is_loopback_url(proxy)
        {
            bail!("env_guard.dead_proxy '{proxy}' must be a loopback http(s) URL");
        }
        if self.env_guard.synthetic_prefixes.is_empty() {
            bail!("env_guard.synthetic_prefixes must contain at least one prefix");
        }
        for prefix in &self.env_guard.synthetic_prefixes {
            if prefix.is_empty()
                || !prefix
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                bail!(
                    "env_guard.synthetic_prefixes entry '{prefix}': only ASCII letters, digits, '-' and '_'"
                );
            }
        }
        for literal in &self.env_guard.synthetic_literals {
            if literal.is_empty()
                || literal.len() > 64
                || !literal
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                bail!(
                    "env_guard.synthetic_literals entry '{literal}': must be 1..=64 ASCII letters, digits, '-' or '_'"
                );
            }
        }
        if let Some(fp) = &self.env_guard.flag_prefix
            && !ENV_NAME.is_match(fp)
        {
            bail!("env_guard.flag_prefix '{fp}': must be uppercase ASCII letters, digits, and '_'");
        }
        if self.env_guard.allow.iter().any(|s| s.trim().is_empty()) {
            bail!("env_guard.allow cannot contain empty entries");
        }
        if self.env_guard.deny.iter().any(|s| s.trim().is_empty()) {
            bail!("env_guard.deny cannot contain empty entries");
        }
        Ok(())
    }

    fn validate_services(&self) -> Result<()> {
        if self.services.is_empty()
            && self.containers.is_empty()
            && self.compose.is_none()
            && self.chaos_providers.is_empty()
        {
            bail!(
                "config must declare at least one service, container, compose, or chaos_provider setup"
            );
        }
        let has_lifecycle_up = self.lifecycle.as_ref().is_some_and(|l| l.up.is_some());
        for (name, svc) in &self.services {
            if !SERVICE_NAME.is_match(name) {
                bail!(
                    "service '{name}': name must start with lowercase letter and use only [a-z0-9-]"
                );
            }
            if let Some(url) = &svc.url {
                if url.trim().is_empty() {
                    bail!("service '{name}': url cannot be empty");
                }
                if !self.env_guard.allow_non_loopback_services && !is_loopback_url(url) {
                    bail!(
                        "service '{name}': url '{url}' must target loopback (127.0.0.1, localhost, or [::1]) unless env_guard.allow_non_loopback_services is true"
                    );
                }
            }
            if let Some(start) = &svc.start {
                if start.trim().is_empty() {
                    bail!("service '{name}': start command cannot be empty");
                }
                if svc.port.is_none() && svc.url.is_none() {
                    bail!("service '{name}': start requires port (or url)");
                }
            }
            if let Some(stop) = &svc.stop
                && stop.trim().is_empty()
            {
                bail!("service '{name}': stop command cannot be empty");
            }
            if let Some(port) = svc.port
                && port == 0
            {
                bail!("service '{name}': port must be between 1 and 65535");
            }
            if svc.url.is_none() && svc.start.is_none() && !(has_lifecycle_up && svc.port.is_some())
            {
                bail!(
                    "service '{name}': must set url, start+port, or port with lifecycle.up configured"
                );
            }
            if let Some(hc) = &svc.healthcheck {
                validate_healthcheck(&format!("service '{name}'"), hc)?;
            }
        }
        Ok(())
    }

    fn validate_containers(&self) -> Result<()> {
        for (name, c) in &self.containers {
            if !CONTAINER_NAME.is_match(name) {
                bail!(
                    "container '{name}': name must start with lowercase letter and use only [a-z0-9_-]"
                );
            }
            if c.image.trim().is_empty()
                || c.image.starts_with('-')
                || c.image
                    .chars()
                    .any(|ch| ch.is_whitespace() || ch.is_control())
            {
                bail!("container '{name}': invalid Docker image '{}'", c.image);
            }
            if c.port == Some(0) {
                bail!("container '{name}': port must be between 1 and 65535");
            }
            if c.container_port == Some(0) {
                bail!("container '{name}': container_port must be between 1 and 65535");
            }
            if c.container_port.is_some() && c.port.is_none() {
                bail!("container '{name}': container_port requires port to be set");
            }
            for (pname, pmap) in &c.ports {
                if !PORT_NAME.is_match(pname) {
                    bail!(
                        "container '{name}': ports '{pname}' must start with lowercase letter and use only [a-z0-9_-]"
                    );
                }
                if pmap.port == 0 {
                    bail!("container '{name}': ports.{pname}.port must be between 1 and 65535");
                }
                if pmap.container_port == Some(0) {
                    bail!(
                        "container '{name}': ports.{pname}.container_port must be between 1 and 65535"
                    );
                }
            }
            for env_key in c.env.keys() {
                if !ENV_NAME.is_match(env_key) {
                    bail!(
                        "container '{name}': env key '{env_key}' must use uppercase ASCII letters, digits, and '_'"
                    );
                }
            }
            if let Some(hc) = &c.healthcheck {
                if c.port.is_none() {
                    bail!("container '{name}': healthcheck requires port to be set");
                }
                validate_healthcheck(&format!("container '{name}'"), hc)?;
            }
            if let Some(setup) = &c.setup {
                if setup.command().trim().is_empty() {
                    bail!("container '{name}': setup command cannot be empty");
                }
                if let HookSpec::Detailed(d) = setup
                    && d.timeout_s == Some(0)
                {
                    bail!("container '{name}': setup timeout_s must be >= 1");
                }
            }
        }
        Ok(())
    }

    fn validate_compose(&self) -> Result<()> {
        let Some(compose) = &self.compose else {
            return Ok(());
        };
        if compose.file.trim().is_empty() || compose.file.split(['/', '\\']).any(|s| s == "..") {
            bail!(
                "compose.file '{}': must be non-empty and free of '..'",
                compose.file
            );
        }
        for svc in &compose.services {
            if svc.trim().is_empty() || svc.starts_with('-') {
                bail!("compose.services entry '{svc}' is invalid");
            }
        }
        if let Some(prefix) = &compose.project_prefix
            && !COMPOSE_PREFIX.is_match(prefix)
        {
            bail!(
                "compose.project_prefix '{prefix}': must use lowercase ASCII letters, digits, '-' or '_'"
            );
        }
        Ok(())
    }

    fn validate_aws(&self) -> Result<()> {
        let Some(aws) = &self.aws else {
            return Ok(());
        };
        if aws.endpoint.trim().is_empty() {
            bail!("aws.endpoint cannot be empty");
        }
        if !self.env_guard.allow_non_loopback_services
            && !aws.endpoint.contains("{{")
            && !is_loopback_url(&aws.endpoint)
        {
            bail!(
                "aws.endpoint '{}' must target loopback (127.0.0.1, localhost, or [::1]) unless env_guard.allow_non_loopback_services is true",
                aws.endpoint
            );
        }
        if aws.region.trim().is_empty() {
            bail!("aws.region cannot be empty");
        }
        if aws.access_key_id.trim().is_empty() {
            bail!("aws.access_key_id cannot be empty");
        }
        if aws.secret_access_key.trim().is_empty() {
            bail!("aws.secret_access_key cannot be empty");
        }
        if let Some(prefix) = &aws.table_prefix
            && prefix.trim().is_empty()
        {
            bail!("aws.table_prefix cannot be empty when set");
        }
        Ok(())
    }

    fn validate_database(&self) -> Result<()> {
        let Some(db) = &self.database else {
            return Ok(());
        };
        if db.host.trim().is_empty() {
            bail!("database.host cannot be empty");
        }
        if !self.env_guard.allow_non_loopback_services && !is_loopback_host(&db.host) {
            bail!(
                "database.host '{}' must be loopback (127.0.0.1, localhost, or ::1) unless env_guard.allow_non_loopback_services is true",
                db.host
            );
        }
        if db.schema.trim().is_empty() {
            bail!("database.schema cannot be empty");
        }
        if let Some(port) = db.port
            && port == 0
        {
            bail!("database.port must be between 1 and 65535");
        }
        if let Some(url) = &db.url {
            if url.trim().is_empty() {
                bail!("database.url cannot be empty");
            }
        } else if db.port.is_none() || db.database.as_deref().is_none_or(|d| d.trim().is_empty()) {
            bail!("database must specify either url or port + database name");
        }
        if let Some(role) = &db.role
            && (role.name.trim().is_empty() || role.password.trim().is_empty())
        {
            bail!("database.role requires non-empty name and password");
        }
        let urls = [
            ("database.url", &db.url),
            ("database.admin_url", &db.admin_url),
        ];
        for (label, url) in urls {
            let Some(url) = url else { continue };
            match db.kind {
                DatabaseKind::Postgres if mysql_db::is_mysql(url) => {
                    bail!("{label} is the address of a MySQL: add `kind: mysql` to `database`")
                }
                DatabaseKind::Mysql => self.validate_mysql_url(label, url)?,
                // One with a template is looked at when it is filled in and used.
                DatabaseKind::Postgres if url.contains("{{") => {}
                // `url` may be only for the programs of the project; `admin_url` is used here.
                DatabaseKind::Postgres if label == "database.url" => {
                    env_guard::validate_postgres_url(url, &self.env_guard).context(label)?;
                }
                DatabaseKind::Postgres => {
                    env_guard::validate_postgres_dsn(url, &self.env_guard).context(label)?;
                }
            }
        }
        match db.kind {
            DatabaseKind::Mysql => self.validate_mysql(db),
            DatabaseKind::Postgres => Ok(()),
        }
    }

    fn validate_mysql_url(&self, label: &str, url: &str) -> Result<()> {
        // Level 2 fills it in, and holds the address to the same then. Level 1 takes `url` as it is,
        // and never uses `admin_url`.
        let is_filled_in = self.is_level2() || label == "database.admin_url";
        if url.contains("{{") && is_filled_in && mysql_db::is_mysql(url) {
            return Ok(());
        }
        let opts = mysql_db::parse_url(url).map_err(|why| anyhow::anyhow!("{label} {why}"))?;
        env_guard::validate_dsn_url(url, &self.env_guard).context(label.to_string())?;
        if label == "database.url" && opts.get_db_name().is_none_or(str::is_empty) {
            bail!(
                "{label} has to end with the name of a database, as in mysql://user:password@127.0.0.1:3306/shop"
            );
        }
        Ok(())
    }

    fn validate_mysql(&self, db: &DatabaseConfig) -> Result<()> {
        if db.schema != default_schema() {
            bail!(
                "database.schema is only for Postgres: in MySQL a schema is a database, and its name goes in database.database"
            );
        }
        if db.url.is_none() && db.role.is_none() {
            bail!("{}", mysql_db::NO_USER);
        }
        let Some(template) = &db.template else {
            return Ok(());
        };
        if !self.is_level2() {
            bail!(
                "database.template is cloned for each run only with `lifecycle`, `slots` or `repo`: add one, or use `reset` in its place"
            );
        }
        let Some(name) = &db.database else {
            bail!("database.template requires database.database");
        };
        if template.eq_ignore_ascii_case(name) {
            bail!("database.template and database.database cannot be the same");
        }
        let Some(admin) = &db.admin_url else {
            bail!(
                "database.template needs database.admin_url, of a user that may create databases: MySQL has no default one"
            );
        };
        if let Some(role) = &db.role {
            if role.name.len() > 32 {
                bail!(
                    "database.role.name '{}' is longer than 32 characters",
                    role.name
                );
            }
            let is_admin = |opts: mysql::Opts| opts.get_user() == Some(role.name.as_str());
            if mysql_db::parse_url(&admin.replace("{{database.port}}", "1")).is_ok_and(is_admin) {
                bail!(
                    "database.role is the user of database.admin_url, and it would lose its privileges: give the role a user of its own"
                );
            }
        }
        Ok(())
    }

    fn validate_redis(&self) -> Result<()> {
        let Some(redis) = &self.redis else {
            return Ok(());
        };
        if redis.host.trim().is_empty() {
            bail!("redis.host cannot be empty");
        }
        if !self.env_guard.allow_non_loopback_services && !is_loopback_host(&redis.host) {
            bail!(
                "redis.host '{}' must be loopback (127.0.0.1, localhost, or ::1) unless env_guard.allow_non_loopback_services is true",
                redis.host
            );
        }
        if let Some(port) = redis.port
            && port == 0
        {
            bail!("redis.port must be between 1 and 65535");
        }
        if let Some(url) = &redis.url {
            if url.trim().is_empty() {
                bail!("redis.url cannot be empty");
            }
            if !self.env_guard.allow_non_loopback_services
                && !url.contains("{{")
                && !is_loopback_dsn(url)
            {
                bail!(
                    "redis.url must target loopback (127.0.0.1, localhost, or [::1]) unless env_guard.allow_non_loopback_services is true"
                );
            }
        } else if redis.port.is_none() {
            bail!("redis must specify either url or port");
        }
        Ok(())
    }

    fn validate_personas(&self) -> Result<()> {
        for (name, persona) in &self.personas {
            if !PERSONA_NAME.is_match(name) {
                bail!("persona '{name}': name must start with a letter and use only [A-Za-z0-9_-]");
            }
            if let Some(svc) = &persona.service
                && !self.services.contains_key(svc)
            {
                bail!("persona '{name}': unknown service '{svc}'");
            }
            match &persona.auth {
                PersonaAuth::HttpLogin {
                    service,
                    path,
                    token_path,
                    header,
                    expect_status,
                    ..
                } => {
                    let target = service.as_ref().or(persona.service.as_ref());
                    if let Some(svc) = target {
                        if !self.services.contains_key(svc) {
                            bail!("persona '{name}': unknown auth service '{svc}'");
                        }
                    } else if self.services.is_empty() {
                        bail!(
                            "persona '{name}': http_login requires at least one service in services"
                        );
                    } else if self.services.len() > 1 {
                        bail!(
                            "persona '{name}': http_login must specify service when multiple services exist"
                        );
                    }
                    if !path.starts_with('/') {
                        bail!("persona '{name}': http_login.path must start with '/'");
                    }
                    if token_path.trim().is_empty() {
                        bail!("persona '{name}': http_login.token_path cannot be empty");
                    }
                    if header.trim().is_empty() {
                        bail!("persona '{name}': http_login.header cannot be empty");
                    }
                    if !(100..=599).contains(expect_status) {
                        bail!("persona '{name}': http_login.expect_status must be 100..=599");
                    }
                }
                PersonaAuth::StaticHeader { header, value } => {
                    if header.trim().is_empty() || value.trim().is_empty() {
                        bail!(
                            "persona '{name}': static_header requires non-empty header and value"
                        );
                    }
                }
                PersonaAuth::Bearer { token } => {
                    if token.trim().is_empty() {
                        bail!("persona '{name}': bearer.token cannot be empty");
                    }
                }
                PersonaAuth::Basic { username, password } => {
                    if username.is_empty() || username.contains(':') || password.is_empty() {
                        bail!(
                            "persona '{name}': basic requires non-empty username (without ':') and password"
                        );
                    }
                }
                PersonaAuth::Script {
                    command, header, ..
                } => {
                    if command.trim().is_empty() || header.trim().is_empty() {
                        bail!("persona '{name}': script requires non-empty command and header");
                    }
                }
            }
        }
        Ok(())
    }

    fn validate_providers(&self) -> Result<()> {
        if !(1..=MAX_PROVIDERS_LIMIT).contains(&self.providers.max_per_run) {
            bail!(
                "providers.max_per_run must be between 1 and {MAX_PROVIDERS_LIMIT}, got {}",
                self.providers.max_per_run
            );
        }
        if self.providers.port_base == 0 {
            bail!("providers.port_base must be >= 1");
        }
        if self.providers.runtime.trim().is_empty() {
            bail!("providers.runtime cannot be empty");
        }
        for p in &self.providers.search_paths {
            let raw = p.split_once(':').map_or(p.as_str(), |(_, rest)| rest);
            if raw.trim().is_empty() || raw.split('/').any(|seg| seg == "..") {
                bail!("providers.search_paths '{p}': must be non-empty and free of '..'");
            }
        }
        Ok(())
    }

    fn validate_chaos_providers(&self) -> Result<()> {
        let mut seen_names = std::collections::BTreeSet::new();
        let mut seen_vars = std::collections::BTreeSet::new();
        for cp in &self.chaos_providers {
            chaos::validate_chaos_provider(cp)?;
            chaos::validate_chaos_provider_env(cp, &self.env_guard)?;
            if !seen_names.insert(&cp.name) {
                bail!(
                    "chaos_providers '{}': duplicate chaos provider name",
                    cp.name
                );
            }
            if let Some(var) = &cp.env_var
                && !seen_vars.insert(var)
            {
                bail!("chaos_providers '{}': duplicate env_var '{var}'", cp.name);
            }
        }
        Ok(())
    }

    fn validate_clock(&self) -> Result<()> {
        let Some(clock) = &self.clock else {
            return Ok(());
        };
        match clock.kind {
            ClockKind::Http => {
                match (&clock.service, &clock.url) {
                    (Some(svc), None) => {
                        if !self.services.contains_key(svc) {
                            bail!("clock.service references unknown service '{svc}'");
                        }
                    }
                    (None, Some(url)) => {
                        if url.trim().is_empty() {
                            bail!("clock.url cannot be empty");
                        }
                        if !self.env_guard.allow_non_loopback_services && !is_loopback_url(url) {
                            bail!(
                                "clock.url '{url}' must target loopback (127.0.0.1, localhost, or [::1]) unless env_guard.allow_non_loopback_services is true"
                            );
                        }
                    }
                    _ => bail!("clock (kind: http) must specify exactly one of service or url"),
                }
                let path = clock.http_path();
                if !path.starts_with('/') || path.bytes().any(|b| b <= 0x1F || b == 0x7F) {
                    bail!(
                        "clock.path '{path}' must start with '/' and contain no control characters"
                    );
                }
                if let Some(h) = &clock.header {
                    crate::env_guard::validate_header(&h.name, &h.value, &self.env_guard)
                        .context("clock.header")?;
                }
                for (k, v) in &clock.headers {
                    crate::env_guard::validate_header(k, v, &self.env_guard)
                        .context("clock.headers")?;
                }
            }
            ClockKind::File => {
                if clock.service.is_some()
                    || clock.url.is_some()
                    || clock.header.is_some()
                    || !clock.headers.is_empty()
                {
                    bail!("clock (kind: file) cannot specify service, url, header, or headers");
                }
                let Some(path) = clock.path.as_deref() else {
                    bail!("clock (kind: file) requires a relative 'path'");
                };
                if path.trim().is_empty()
                    || Path::new(path).is_absolute()
                    || path.starts_with('/')
                    || path.starts_with('\\')
                    || path.split(['/', '\\']).any(|seg| seg == "..")
                {
                    bail!("clock.path '{path}' must be a non-empty relative path free of '..'");
                }
            }
        }
        Ok(())
    }

    fn validate_lifecycle(&self) -> Result<()> {
        let Some(lc) = &self.lifecycle else {
            return Ok(());
        };
        let hooks = [
            ("prepare", &lc.prepare),
            ("build", &lc.build),
            ("template", &lc.template),
            ("up", &lc.up),
            ("down", &lc.down),
            ("reset", &lc.reset),
            ("reset_reused", &lc.reset_reused),
            ("teardown", &lc.teardown),
        ];
        for (name, hook) in hooks {
            if let Some(h) = hook {
                if h.command().trim().is_empty() {
                    bail!("lifecycle.{name}: command cannot be empty");
                }
                if let HookSpec::Detailed(d) = h
                    && d.timeout_s == Some(0)
                {
                    bail!("lifecycle.{name}: timeout_s must be >= 1");
                }
            }
        }
        Ok(())
    }

    fn validate_slots_and_ports(&self) -> Result<()> {
        let mut seen: HashMap<u16, String> = HashMap::new();
        let mut register = |port: u16, owner: String| -> Result<()> {
            if let Some(prev) = seen.insert(port, owner.clone()) {
                bail!("duplicate base port {port}: used by both {prev} and {owner}");
            }
            Ok(())
        };

        for (name, svc) in &self.services {
            if let Some(port) = svc.port {
                register(port, format!("services.{name}"))?;
            }
        }
        for (name, container) in &self.containers {
            if let Some(port) = container.port {
                register(port, format!("containers.{name}"))?;
            }
            for (pname, pmap) in &container.ports {
                register(pmap.port, format!("containers.{name}.ports.{pname}"))?;
            }
        }
        if let Some(db) = &self.database
            && let Some(port) = db.port
        {
            register(port, "database".to_string())?;
        }
        if let Some(redis) = &self.redis
            && let Some(port) = redis.port
        {
            register(port, "redis".to_string())?;
        }
        for cp in &self.chaos_providers {
            if let Some(port) = cp.port {
                register(port, format!("chaos_providers.{}", cp.name))?;
            }
        }

        let max_provider_port = self
            .providers
            .port_base
            .checked_add((self.providers.max_per_run - 1) as u16)
            .ok_or_else(|| anyhow::anyhow!("providers port range overflows u16"))?;
        if let Some(slots) = &self.slots {
            if slots.max == 0 || slots.max > MAX_SLOTS_LIMIT {
                bail!(
                    "slots.max must be between 1 and {MAX_SLOTS_LIMIT}, got {}",
                    slots.max
                );
            }
            if slots.default == 0 || slots.default > slots.max {
                bail!(
                    "slots.default ({}) must be between 1 and slots.max ({})",
                    slots.default,
                    slots.max
                );
            }
            for (name, &port) in &slots.ports {
                if !PORT_NAME.is_match(name) {
                    bail!(
                        "slots.ports '{name}': name must start with lowercase letter and use only [a-z0-9_-]"
                    );
                }
                if port == 0 {
                    bail!("slots.ports.{name}: port must be between 1 and 65535");
                }
                register(port, format!("slots.ports.{name}"))?;
            }
            for k in slots.env.keys() {
                if !ENV_NAME.is_match(k) {
                    bail!("slots.env '{k}': env name must use uppercase ASCII, digits, and '_'");
                }
            }

            // Ensure no declared port or provider port overflows u16 at max slot.
            let max_offset = slots.port_offset.offset(slots.max)?;
            for (&port, owner) in &seen {
                if port.checked_add(max_offset).is_none() {
                    bail!(
                        "port {port} ({owner}) + max slot offset {max_offset} (slot {}) exceeds 65535",
                        slots.max
                    );
                }
            }
            if max_provider_port.checked_add(max_offset).is_none() {
                bail!(
                    "providers port range ending at {max_provider_port} + max slot offset {max_offset} exceeds 65535"
                );
            }
        }
        // Check provider port range against all declared base ports (both Level 1 and Level 2).
        for p in self.providers.port_base..=max_provider_port {
            if let Some(owner) = seen.get(&p) {
                bail!("provider port {p} collides with {owner}");
            }
        }
        Ok(())
    }

    fn validate_mutant(&self) -> Result<()> {
        if self.mutant.max_patch_bytes == 0 || self.mutant.max_patch_bytes > MAX_PATCH_BYTES_LIMIT {
            bail!(
                "mutant.max_patch_bytes must be between 1 and {MAX_PATCH_BYTES_LIMIT}, got {}",
                self.mutant.max_patch_bytes
            );
        }
        for (label, list) in [
            ("mutant.allow_paths", &self.mutant.allow_paths),
            ("mutant.deny_paths", &self.mutant.deny_paths),
        ] {
            for p in list {
                if p.trim().is_empty() || p.starts_with('/') || p.split('/').any(|s| s == "..") {
                    bail!("{label} '{p}': must be a relative path without '..'");
                }
            }
        }
        for p in &self.mutant.copy_from_clean {
            let trimmed = p.trim_end_matches('/');
            if trimmed.is_empty()
                || p.trim() != p
                || p.starts_with('/')
                || p.contains('\\')
                || p.chars().any(char::is_control)
                || Path::new(p).is_absolute()
                || trimmed
                    .split('/')
                    .any(|s| s.is_empty() || s == "." || s == "..")
            {
                bail!("mutant.copy_from_clean '{p}': must be a relative path without '..'");
            }
        }
        for pat in &self.mutant.forbidden_added_patterns {
            if pat.is_empty() {
                bail!("mutant.forbidden_added_patterns cannot contain an empty pattern");
            }
            Regex::new(pat).with_context(|| {
                format!("mutant.forbidden_added_patterns invalid regex '{pat}'")
            })?;
        }
        Ok(())
    }

    fn validate_formal(&self) -> Result<()> {
        if self.formal.default_hidden > 64 {
            bail!(
                "formal.default_hidden must be <= 64, got {}",
                self.formal.default_hidden
            );
        }
        if self.formal.default_limit == 0 || self.formal.default_limit > 1_000_000 {
            bail!(
                "formal.default_limit must be between 1 and 1000000, got {}",
                self.formal.default_limit
            );
        }
        for p in &self.formal.library_paths {
            if p.trim().is_empty() || p.split('/').any(|s| s == "..") {
                bail!("formal.library_paths '{p}': must be non-empty and free of '..'");
            }
        }
        let mut marked = std::collections::BTreeSet::new();
        for p in &self.formal.priority_models {
            let key = p.trim().trim_start_matches("./");
            if key.is_empty() || key.split('/').any(|s| s == "..") {
                bail!("formal.priority_models '{p}': must be non-empty and free of '..'");
            }
            if !marked.insert(key.to_string()) {
                bail!("formal.priority_models '{p}': listed more than once");
            }
        }
        Ok(())
    }
}

fn validate_healthcheck(owner: &str, hc: &HealthcheckConfig) -> Result<()> {
    if !hc.path.starts_with('/') {
        bail!("{owner}: healthcheck.path must start with '/'");
    }
    if !(100..=599).contains(&hc.status) {
        bail!("{owner}: healthcheck.status must be 100..=599");
    }
    if hc.timeout_s == 0 {
        bail!("{owner}: healthcheck.timeout_s must be >= 1");
    }
    if hc.interval_ms == 0 {
        bail!("{owner}: healthcheck.interval_ms must be >= 1");
    }
    Ok(())
}

/// Checks that an HTTP(S) URL strictly targets loopback without userinfo, query, or fragment tricks.
pub fn is_loopback_url(url: &str) -> bool {
    crate::env_guard::is_loopback_url(url)
}

/// Checks that a database/redis URL (e.g. `postgres://user:pass@127.0.0.1:5432/db`,
/// `redis://:pass@localhost:6379`) targets loopback.
pub fn is_loopback_dsn(url: &str) -> bool {
    crate::env_guard::is_loopback_dsn(url)
}

fn is_loopback_host(host: &str) -> bool {
    crate::env_guard::is_loopback_host(host)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEVEL1_YAML: &str = r#"
version: 2
services:
  api:
    url: http://127.0.0.1:3000
    healthcheck:
      path: /health
database:
  kind: postgres
  url: postgres://app:app@127.0.0.1:5432/app_test
redis:
  url: redis://127.0.0.1:6379
reset: "psql $DATABASE_URL -c 'TRUNCATE orders CASCADE'"
personas:
  alice:
    service: api
    auth:
      type: http_login
      path: /auth/login
      body: { email: "alice@example.test", password: "qa-password" }
      token_path: token
"#;

    const LEVEL2_YAML: &str = r#"
version: 2
repo: ../shop
workdir: .anabasis
http_delay_ms: 400
services:
  shop-api:
    port: 18080
    log_file: .verify/logs/shop-api.log
    pid_file: .verify/shop-api.pid
    healthcheck: { path: /health, status: 200, timeout_s: 60 }
  admin-api:
    port: 18081
    log_file: .verify/logs/admin-api.log
    pid_file: .verify/admin-api.pid
    healthcheck: { path: /health, status: 200, timeout_s: 60 }
database:
  kind: postgres
  port: 55432
  database: shop_verify
  template: shop_qa_clean
  admin_url: "host=127.0.0.1 port={{database.port}} user=postgres password=postgres dbname=postgres"
  role:
    name: shop_qa_repro
    password: shop-qa-repro
redis:
  port: 56379
  password: verify
  flush_on_reset: true
personas:
  customerA:
    service: shop-api
    auth:
      type: http_login
      path: /v1/auth/login
      credentials_file: tests/fixtures/accounts.json
      body: { email: "{{fixtures.customerA.email}}", password: "{{fixtures.customerA.password}}" }
      token_path: accessToken
  admin:
    service: admin-api
    auth:
      type: http_login
      path: /v1/auth/login
      credentials_file: tests/fixtures/accounts.json
      body: { email: "{{fixtures.admin.email}}", password: "{{fixtures.admin.password}}" }
      token_path: accessToken
env_guard:
  dead_proxy: http://127.0.0.1:9
  flag_prefix: VERIFY_
  synthetic_prefixes: [verify-, qa-]
providers:
  search_paths: [providers, "verify:tools/verify"]
  port_base: 59993
  max_per_run: 6
slots:
  default: 4
  max: 8
  port_offset: { base: 2000, step: 100 }
  ports:
    kafka: 59092
    identity: 59981
    payments: 59990
    shipping: 59991
    shipping_events: 59992
  env:
    VERIFY_ROOT: "{{worktree}}"
    COMPOSE_PROJECT_NAME: "shop-qa-v{{slot}}"
    VERIFY_SHOP_PORT: "{{services.shop-api.port}}"
lifecycle:
  prepare: "bun install --frozen-lockfile && bunx prisma generate"
  up: "bash tools/verify/scripts/up.sh {{services}}"
  down: "bash tools/verify/scripts/down.sh"
  reset: "docker compose -f tools/verify/docker-compose.verify.yml -p shop-qa-v{{slot}} rm -s -f -v kafka zookeeper"
  teardown: "docker compose -f tools/verify/docker-compose.verify.yml -p shop-qa-v{{slot}} down -v --remove-orphans"
mutant:
  allow_paths: ["apps/", "libs/"]
  deny_paths: ["libs/test-tools/"]
formal:
  library_paths: ["formal"]
  default_hidden: 0
  default_stutter: true
  default_limit: 100000
"#;

    #[test]
    fn parses_level1_plug_and_play_config() {
        let cfg = ProjectConfig::parse_str(LEVEL1_YAML).unwrap();
        assert!(!cfg.is_level2());
        assert_eq!(cfg.services.len(), 1);
        assert_eq!(
            cfg.env_guard.dead_proxy.as_deref(),
            Some("http://127.0.0.1:9")
        );
        assert!(cfg.personas.contains_key("alice"));
    }

    #[test]
    fn parses_level2_config() {
        let cfg = ProjectConfig::parse_str(LEVEL2_YAML).unwrap();
        assert!(cfg.is_level2());
        assert_eq!(cfg.services.len(), 2);
        assert_eq!(cfg.http_delay_ms, 400);
        assert_eq!(cfg.slot_port(18080, 0).unwrap(), 18080);
        assert_eq!(cfg.slot_port(18080, 1).unwrap(), 20180);
        assert_eq!(cfg.slot_port(55432, 4).unwrap(), 57832);
        assert_eq!(cfg.slot_port(59993, 8).unwrap(), 62793);
    }

    #[test]
    fn rejects_duplicate_ports_across_services_db_and_slots() {
        let yaml = r#"
services:
  api-a: { port: 8080, start: "node a.js" }
  api-b: { port: 8080, start: "node b.js" }
"#;
        let err = ProjectConfig::parse_str(yaml).unwrap_err().to_string();
        assert!(err.contains("duplicate base port 8080"), "{err}");

        let yaml_db_collision = r#"
services:
  api: { port: 5432, start: "node a.js" }
database:
  port: 5432
  database: test_db
"#;
        let err = ProjectConfig::parse_str(yaml_db_collision)
            .unwrap_err()
            .to_string();
        assert!(err.contains("duplicate base port 5432"), "{err}");
    }

    #[test]
    fn a_mysql_that_cannot_work_says_what_to_change() {
        let parse = |database: &str, more: &str| {
            ProjectConfig::parse_str(&format!(
                "services: {{ api: {{ url: 'http://127.0.0.1:1' }} }}\n{more}\ndatabase: {{ {database} }}"
            ))
        };
        let level2 = "lifecycle: { up: 'true' }";
        let template = "kind: mysql, port: 3306, database: shop, template: clean, \
                        role: { name: qa, password: verify-qa }";
        let admin = |url: &str| format!("{template}, admin_url: '{url}'");
        let good = admin("mysql://root:pw@127.0.0.1:{{database.port}}");
        let config = parse(&good, level2).unwrap();
        assert_eq!(config.database_kind(), DatabaseKind::Mysql);
        let guard = |config: &ProjectConfig| {
            let of = env_guard::EnvOrigin::Env;
            env_guard::validate_env(of, "MYSQL_DATABASE", "other", &config.env_guard)
        };
        assert!(guard(&config).is_err());
        let allowed = format!("{level2}\nenv_guard: {{ allow: [MYSQL_DATABASE] }}");
        let one = parse(&good, &allowed).unwrap();
        guard(&one).unwrap();
        // The others are still protected.
        let of = env_guard::EnvOrigin::Env;
        assert!(env_guard::validate_env(of, "MYSQL_HOST", "127.0.0.1", &one.env_guard).is_err());

        for (database, more, why) in [
            ("url: 'mysql://a:b@127.0.0.1/shop'", "", "add `kind: mysql`"),
            (
                "kind: mysql, url: 'postgres://a:b@127.0.0.1/shop'",
                "",
                "mysql:// address",
            ),
            (
                "kind: mysql, url: 'mysql://a:b@127.0.0.1'",
                "",
                "the name of a database",
            ),
            (
                "kind: mysql, url: 'mysql://a:b@db.example.com/shop'",
                "",
                "loopback",
            ),
            (
                "kind: mysql, url: 'mysql://a:b@127.0.0.1/shop?host=db.example.com'",
                "",
                "no parameters",
            ),
            (
                "kind: mysql, url: 'mysql://a:b@db.example.com/shop{{x}}'",
                "",
                "loopback",
            ),
            (
                "kind: mysql, port: 3306, database: shop",
                "",
                "no default user",
            ),
            (
                "kind: mysql, url: 'mysql://a:b@127.0.0.1/shop', schema: sales",
                "",
                "only for Postgres",
            ),
            (&good, "", "add one, or use `reset`"),
            (template, level2, "needs database.admin_url"),
            (&admin("mysql://root:pw@db.example.com"), level2, "loopback"),
            (
                &admin("mysql://qa:pw@127.0.0.1"),
                level2,
                "a user of its own",
            ),
            (&good.replace("clean", "SHOP"), level2, "cannot be the same"),
        ] {
            let error = format!("{:#}", parse(database, more).unwrap_err());
            assert!(error.contains(why), "{database}: {error}");
        }
    }

    #[test]
    fn rejects_non_loopback_urls_by_default() {
        for bad_url in [
            "https://prod.example.com",
            "http://127.0.0.1.nip.io:3000",
            "http://127.0.0.1@evil.example:3000",
            "http://10.0.0.5:3000",
        ] {
            let yaml = format!("services:\n  api: {{ url: \"{bad_url}\" }}\n");
            assert!(
                ProjectConfig::parse_str(&yaml).is_err(),
                "should reject {bad_url}"
            );
        }
        let prisma = "services: { api: { url: 'http://127.0.0.1:1' } }\ndatabase: { url: 'postgres://u:p@127.0.0.1:5432/shop?schema=public' }\n";
        ProjectConfig::parse_str(prisma).unwrap();
        for (label, address) in [
            ("url", "postgres://u:p@127.0.0.1/shop?host=db.example.com"),
            (
                "url",
                "postgres://u:p@127.0.0.1/shop?schema=public&host=db.example.com",
            ),
            ("admin_url", "postgres://postgres:p@db.example.com/postgres"),
            ("admin_url", "host=db.example.com user=postgres"),
        ] {
            let yaml = format!(
                "services: {{ api: {{ url: 'http://127.0.0.1:1' }} }}\ndatabase: {{ port: 5432, database: shop, {label}: '{address}' }}\n"
            );
            let error = format!("{:#}", ProjectConfig::parse_str(&yaml).unwrap_err());
            assert!(error.contains("loopback"), "{address}: {error}");
            let allowed = format!("{yaml}env_guard: {{ allow_non_loopback_services: true }}\n");
            ProjectConfig::parse_str(&allowed).unwrap();
        }
    }

    #[test]
    fn rejects_empty_commands_unknown_fields_and_incoherent_slots() {
        assert!(ProjectConfig::parse_str("services: {}").is_err());
        assert!(
            ProjectConfig::parse_str(
                "services:\n  api: { url: http://127.0.0.1:3000 }\nunknown_key: 1\n"
            )
            .is_err()
        );
        assert!(
            ProjectConfig::parse_str("services:\n  api: { start: \"   \", port: 3000 }\n").is_err()
        );
        assert!(
            ProjectConfig::parse_str(
                "services:\n  api: { url: http://127.0.0.1:3000 }\nslots: { default: 5, max: 4 }\n"
            )
            .is_err()
        );
        // Port overflow at max slot
        assert!(
            ProjectConfig::parse_str(
                "services:\n  api: { port: 64000, start: \"node a.js\" }\nslots: { default: 1, max: 4, port_offset: { base: 2000, step: 100 } }\n"
            )
            .is_err()
        );
        // Persona referencing unknown service
        assert!(
            ProjectConfig::parse_str(
                "services:\n  api: { url: http://127.0.0.1:3000 }\npersonas:\n  bob:\n    service: missing\n    auth: { type: bearer, token: qa-1 }\n"
            )
            .is_err()
        );
    }

    #[test]
    fn the_keys_of_a_limiter_have_a_fixed_part_and_a_redis() {
        let parse = |pattern: &str, redis: &str| {
            ProjectConfig::parse_str(&format!(
                "version: 2\nservices: {{ api: {{ url: 'http://127.0.0.1:1' }} }}\n{redis}http_rate_limit: {{ max: 3, per_ms: 1000, clear: {{ redis: '{pattern}' }} }}\n"
            ))
        };
        let redis = "redis: { port: 6379 }\n";
        for good in ["throttle:*", "{GET/orders:127.0.0.1}*", "rl/api:*:hits"] {
            parse(good, redis).unwrap();
        }
        let long = format!("{}*", "a".repeat(200));
        for bad in [
            "*",
            "*throttle",
            "throttle:",
            "a b*",
            "a[bc]*",
            "a?*",
            "a\\*",
            &long,
        ] {
            let err = parse(bad, redis).unwrap_err().to_string();
            assert!(err.contains("http_rate_limit.clear"), "{bad}: {err}");
        }
        let err = parse("throttle:*", "").unwrap_err().to_string();
        assert!(err.contains("needs `redis`"), "{err}");
    }

    #[test]
    fn rejects_invalid_mutant_regex_and_traversal() {
        let bad_regex = r#"
services:
  api: { url: http://127.0.0.1:3000 }
mutant:
  forbidden_added_patterns: ["[unclosed"]
"#;
        assert!(ProjectConfig::parse_str(bad_regex).is_err());

        let bad_path = r#"
services:
  api: { url: http://127.0.0.1:3000 }
mutant:
  allow_paths: ["../outside"]
"#;
        assert!(ProjectConfig::parse_str(bad_path).is_err());
    }

    #[test]
    fn supports_explicitly_disabling_dead_proxy_and_rejects_remote_db_host() {
        let disabled_null = ProjectConfig::parse_str(
            "services:\n  api: { url: http://127.0.0.1:3000 }\nenv_guard:\n  dead_proxy: null\n",
        )
        .unwrap();
        assert_eq!(disabled_null.env_guard.dead_proxy, None);

        let disabled_empty = ProjectConfig::parse_str(
            "services:\n  api: { url: http://127.0.0.1:3000 }\nenv_guard:\n  dead_proxy: \"\"\n",
        )
        .unwrap();
        assert_eq!(disabled_empty.env_guard.dead_proxy.as_deref(), Some(""));

        assert!(
            ProjectConfig::parse_str(
                "services:\n  api: { url: http://127.0.0.1:3000 }\nenv_guard:\n  dead_proxy: http://evil.example:8080\n"
            )
            .is_err()
        );
        assert!(
            ProjectConfig::parse_str(
                "services:\n  api: { url: http://127.0.0.1:3000 }\ndatabase:\n  host: prod.db.internal\n  port: 5432\n  database: prod\n"
            )
            .is_err()
        );
    }

    #[test]
    fn validates_mutant_copy_from_clean_and_synthetic_literals() {
        let valid = ProjectConfig::parse_str(
            r#"
services:
  api: { url: http://127.0.0.1:3000 }
mutant:
  copy_from_clean: ["node_modules", "dist/", "apps/api/dist"]
"#,
        )
        .unwrap();
        assert_eq!(
            valid.mutant.copy_from_clean,
            vec!["node_modules", "dist/", "apps/api/dist"]
        );
        assert_eq!(valid.env_guard.synthetic_literals, vec!["local", "test"]);

        for bad in [
            "../escape",
            "/abs/path",
            "",
            "a/./b",
            r"a\b",
            "  node_modules",
        ] {
            let yaml = format!(
                "services:\n  api: {{ url: http://127.0.0.1:3000 }}\nmutant:\n  copy_from_clean: ['{bad}']\n"
            );
            assert!(
                ProjectConfig::parse_str(&yaml).is_err(),
                "should reject copy_from_clean '{bad}'"
            );
        }

        // Empty synthetic_literals is allowed (disables literal bypasses); invalid chars rejected.
        let empty_lits = ProjectConfig::parse_str(
            "services:\n  api: { url: http://127.0.0.1:3000 }\nenv_guard:\n  synthetic_literals: []\n",
        )
        .unwrap();
        assert!(empty_lits.env_guard.synthetic_literals.is_empty());

        assert!(
            ProjectConfig::parse_str(
                "services:\n  api: { url: http://127.0.0.1:3000 }\nenv_guard:\n  synthetic_literals: [\"bad literal\"]\n"
            )
            .is_err()
        );
    }

    #[test]
    fn parses_and_validates_chaos_providers_and_clock() {
        let yaml = r#"
version: 2
services:
  api:
    url: http://127.0.0.1:3000
chaos_providers:
  - name: payment-gateway
    env_var: PAYMENT_GATEWAY_URL
    routes:
      - method: POST
        path: /v1/transfers/*
        status: 201
        body: { ok: true }
clock:
  kind: http
  service: api
  path: /dev/clock
  header:
    name: x-clock-key
    value: qa-clock-secret
"#;
        let cfg = ProjectConfig::parse_str(yaml).unwrap();
        assert_eq!(cfg.chaos_providers.len(), 1);
        assert_eq!(cfg.chaos_providers[0].name, "payment-gateway");
        assert_eq!(cfg.chaos_providers[0].port, None);
        let clock = cfg.clock.as_ref().unwrap();
        assert_eq!(clock.kind, ClockKind::Http);
        assert_eq!(clock.http_path(), "/dev/clock");

        // File clock mode validates relative path and rejects traversal.
        let file_clock = ProjectConfig::parse_str(
            r#"
services:
  api: { url: http://127.0.0.1:3000 }
clock:
  kind: file
  path: .anabasis/virtual-clock.json
"#,
        )
        .unwrap();
        assert_eq!(file_clock.clock.as_ref().unwrap().kind, ClockKind::File);

        assert!(
            ProjectConfig::parse_str(
                "services:\n  api: { url: http://127.0.0.1:3000 }\nclock:\n  kind: file\n  path: ../escape.json\n"
            )
            .is_err()
        );
        assert!(
            ProjectConfig::parse_str(
                "services:\n  api: { url: http://127.0.0.1:3000 }\nclock:\n  kind: http\n  url: https://evil.example\n"
            )
            .is_err()
        );
        // Duplicate explicit port between service and chaos provider rejected.
        assert!(
            ProjectConfig::parse_str(
                "services:\n  api: { port: 4100, start: \"node a.js\" }\nchaos_providers:\n  - name: gw\n    port: 4100\n"
            )
            .is_err()
        );
    }
}
