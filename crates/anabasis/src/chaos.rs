//! Built-in declarative HTTP chaos/mock provider (`std::net::TcpListener`, zero
//! external scripts and zero extra Cargo crates).
//!
//! Each configured [`ChaosProviderConfig`] spins up a loopback-only
//! (`127.0.0.1:<port>`) HTTP/1.1 server on a dedicated accept thread with
//! interruptible fault delays, programmable fault injection (`normal`,
//! `status`, `delay`, `timeout_after_accept`, `drop`, `duplicate`, `reorder`),
//! loopback-only webhook/callback delivery with `{{request.body.<path>}}` and
//! `{{call_index}}` template rendering, inspectable call records, and clean
//! RAII teardown on [`Drop`] (zero leaked threads or ports).

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::EnvGuardConfig;
use crate::env_guard::{self, EnvOrigin};
use crate::json_match;
use crate::redact;
use crate::spec::HttpMethod;

/// Maximum deterministic delay or hold duration accepted by `delay` / `timeout_after_accept`.
pub const MAX_CHAOS_DELAY_MS: u64 = 30_000;
/// Minimum duplicate callback deliveries for `ChaosFault::Duplicate`.
pub const MIN_DUPLICATE_TIMES: usize = 2;
/// Maximum duplicate callback deliveries for `ChaosFault::Duplicate`.
pub const MAX_DUPLICATE_TIMES: usize = 5;
/// Minimum buffer size for `ChaosFault::Reorder`.
pub const MIN_REORDER_BUFFER: usize = 2;
/// Maximum buffer size for `ChaosFault::Reorder`.
pub const MAX_REORDER_BUFFER: usize = 10;
/// Maximum nesting depth for `ChaosFault::Delay { inner }`.
const MAX_FAULT_NESTING: usize = 8;
/// Maximum incoming HTTP request header bytes accepted by the chaos server (64 KiB).
const MAX_REQUEST_HEADER_BYTES: usize = 64 * 1024;
/// Maximum incoming HTTP request body bytes accepted by the chaos server (4 MiB).
const MAX_REQUEST_BODY_BYTES: usize = 4 * 1024 * 1024;
/// Maximum HTTP response payload read back from a callback target (2 MiB).
const MAX_CALLBACK_RESPONSE_BYTES: u64 = 2 * 1024 * 1024;

static CHAOS_NAME_RE: std::sync::LazyLock<Regex> =
    std::sync::LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9-]{0,63}$").unwrap());
static REQUEST_BODY_PLACEHOLDER_RE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
    Regex::new(r"\{\{request\.body(?:\.([A-Za-z0-9_.-]+))?\}\}").unwrap()
});
static CALL_INDEX_PLACEHOLDER: &str = "{{call_index}}";

/// Returns `true` when `name` matches `^[a-z0-9][a-z0-9-]{0,63}$`.
pub fn is_valid_chaos_name(name: &str) -> bool {
    CHAOS_NAME_RE.is_match(name)
}

// -----------------------------------------------------------------------------
// Declarative schema (shared by `anabasis.yaml` and reproduction `requires`)
// -----------------------------------------------------------------------------

/// Declarative configuration for one built-in loopback chaos/mock HTTP server.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ChaosProviderConfig {
    pub name: String,
    /// Optional env var injected into services as `http://127.0.0.1:<port>`.
    #[serde(default)]
    pub env_var: Option<String>,
    /// Optional loopback TCP port (`1..=65535`). If omitted, binds ephemeral `127.0.0.1:0`.
    #[serde(default)]
    pub port: Option<u16>,
    /// Declarative routes matched in order when responding normally.
    #[serde(default)]
    pub routes: Vec<ChaosRoute>,
}

/// One declarative HTTP route on a chaos provider.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ChaosRoute {
    /// Optional HTTP method filter; matches any method when omitted.
    #[serde(default)]
    pub method: Option<HttpMethod>,
    /// Exact path (e.g. `/v1/transfers`) or suffix wildcard (e.g. `/v1/transfers/*`).
    pub path: String,
    #[serde(default = "default_status_200")]
    pub status: u16,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub body: Option<Value>,
    #[serde(default)]
    pub body_text: Option<String>,
}

fn default_status_200() -> u16 {
    200
}

fn default_post_method() -> HttpMethod {
    HttpMethod::Post
}

/// Declarative webhook/callback dispatched from a chaos provider to a declared local service.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ChaosCallback {
    /// Target service declared in `anabasis.yaml` (strictly resolved to loopback).
    pub service: String,
    #[serde(default = "default_post_method")]
    pub method: HttpMethod,
    /// Request path starting with `/`; supports `{{request.body.<path>}}` and `{{call_index}}`.
    pub path: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub body: Option<Value>,
    #[serde(default)]
    pub body_text: Option<String>,
}

/// Programmable distributed fault rule installed on a chaos provider.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ChaosFault {
    /// Respond normally according to the matching route.
    Normal,
    /// Force an HTTP status code (e.g. `429`, `500`, `503`) with optional body and headers.
    Status {
        status: u16,
        #[serde(default)]
        body: Option<Value>,
        #[serde(default)]
        body_text: Option<String>,
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
    /// Delay deterministically (`1..=30_000` ms) before applying `inner` (defaults to `Normal`).
    Delay {
        delay_ms: u64,
        #[serde(default)]
        inner: Option<Box<ChaosFault>>,
    },
    /// Simulates a real ambiguous failure (`SendAmbiguous`): marks the request as
    /// `accepted: true`, optionally fires `callback` against a declared local service,
    /// holds the socket open for `hold_ms`, and closes TCP without sending an HTTP response.
    TimeoutAfterAccept {
        hold_ms: u64,
        #[serde(default)]
        callback: Option<ChaosCallback>,
    },
    /// Closes the TCP connection immediately with zero response bytes (`accepted: false`).
    Drop,
    /// Responds normally and dispatches `callback` `times` (`2..=5`) times against the target
    /// service, simulating duplicate webhook delivery.
    Duplicate {
        times: usize,
        #[serde(default)]
        delay_between_ms: Option<u64>,
        callback: ChaosCallback,
    },
    /// Buffers callbacks/deliveries and dispatches them in reverse order (or the declared
    /// `order` permutation) once `buffer_size` (`2..=10`) is reached or `flush` is called.
    Reorder {
        buffer_size: usize,
        #[serde(default)]
        order: Option<Vec<usize>>,
        #[serde(default)]
        callback: Option<ChaosCallback>,
    },
}

impl ChaosFault {
    /// Canonical snake_case fault identifier recorded in [`ChaosCallRecord::fault_applied`].
    pub fn kind_name(&self) -> String {
        match self {
            ChaosFault::Normal => "normal".to_string(),
            ChaosFault::Status { .. } => "status".to_string(),
            ChaosFault::Delay { inner: None, .. } => "delay".to_string(),
            ChaosFault::Delay {
                inner: Some(inner), ..
            } => match inner.as_ref() {
                ChaosFault::Normal => "delay".to_string(),
                other => format!("delay:{}", other.kind_name()),
            },
            ChaosFault::TimeoutAfterAccept { .. } => "timeout_after_accept".to_string(),
            ChaosFault::Drop => "drop".to_string(),
            ChaosFault::Duplicate { .. } => "duplicate".to_string(),
            ChaosFault::Reorder { .. } => "reorder".to_string(),
        }
    }

    /// Collects all target service names referenced by callbacks inside this fault.
    pub fn collect_callback_services(&self, out: &mut Vec<String>) {
        match self {
            ChaosFault::Delay {
                inner: Some(inner), ..
            } => inner.collect_callback_services(out),
            ChaosFault::TimeoutAfterAccept {
                callback: Some(cb), ..
            } => out.push(cb.service.clone()),
            ChaosFault::Duplicate { callback, .. } => out.push(callback.service.clone()),
            ChaosFault::Reorder {
                callback: Some(cb), ..
            } => out.push(cb.service.clone()),
            _ => {}
        }
    }

    /// Collects references to all [`ChaosCallback`]s inside this fault.
    pub fn collect_callbacks<'a>(&'a self, out: &mut Vec<&'a ChaosCallback>) {
        match self {
            ChaosFault::Delay {
                inner: Some(inner), ..
            } => inner.collect_callbacks(out),
            ChaosFault::TimeoutAfterAccept {
                callback: Some(cb), ..
            } => out.push(cb),
            ChaosFault::Duplicate { callback, .. } => out.push(callback),
            ChaosFault::Reorder {
                callback: Some(cb), ..
            } => out.push(cb),
            _ => {}
        }
    }
}

/// Inspectable record of one HTTP request received by a chaos provider.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChaosCallRecord {
    /// 1-based sequential call index on this provider.
    pub index: usize,
    pub method: String,
    pub path: String,
    pub headers: BTreeMap<String, String>,
    pub body: Value,
    pub accepted: bool,
    pub fault_applied: String,
    pub responded_status: Option<u16>,
    pub timestamp_ms: u64,
}

/// Outcome record for one callback HTTP delivery attempted by a chaos provider.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CallbackDeliveryRecord {
    pub service: String,
    pub method: String,
    pub path: String,
    pub status: Option<u16>,
    pub error: Option<String>,
    pub body: Value,
}

/// Metadata record for one active chaos provider (persisted to `chaos-providers.json`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChaosRecord {
    pub name: String,
    pub port: u16,
    pub env_var: Option<String>,
    pub url: String,
}

/// Result returned by [`ChaosProviderHandle::deliver`] and [`ChaosProviderHandle::flush`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DeliverySummary {
    pub delivered: usize,
    pub failed: usize,
    pub buffered: usize,
    pub deliveries: Vec<CallbackDeliveryRecord>,
}

// -----------------------------------------------------------------------------
// Validation helpers
// -----------------------------------------------------------------------------

/// Validates a [`ChaosProviderConfig`] structurally (independent of `env_guard`).
pub fn validate_chaos_provider(cfg: &ChaosProviderConfig) -> Result<()> {
    if !is_valid_chaos_name(&cfg.name) {
        bail!(
            "chaos provider '{}': name must match ^[a-z0-9][a-z0-9-]{{0,63}}$",
            cfg.name
        );
    }
    if cfg.port == Some(0) {
        bail!(
            "chaos provider '{}': port must be between 1 and 65535",
            cfg.name
        );
    }
    if let Some(var) = &cfg.env_var
        && var.trim().is_empty()
    {
        bail!("chaos provider '{}': env_var cannot be empty", cfg.name);
    }
    for (idx, route) in cfg.routes.iter().enumerate() {
        validate_chaos_route(route)
            .with_context(|| format!("chaos provider '{}' route[{idx}]", cfg.name))?;
    }
    Ok(())
}

/// Validates a [`ChaosProviderConfig`]'s `env_var` against `env_guard`.
pub fn validate_chaos_provider_env(
    cfg: &ChaosProviderConfig,
    env_guard_cfg: &EnvGuardConfig,
) -> Result<()> {
    if let Some(var) = &cfg.env_var {
        env_guard::validate_env(EnvOrigin::Env, var, "http://127.0.0.1:1", env_guard_cfg)
            .with_context(|| format!("chaos provider '{}': env_var", cfg.name))?;
    }
    Ok(())
}

/// Validates a route path pattern: must start with `/`, and `*` is allowed only as the final char.
pub fn validate_route_pattern(path: &str) -> Result<()> {
    if !path.starts_with('/') {
        bail!("route path '{path}' must start with '/'");
    }
    if path.bytes().any(|b| b <= 0x1F || b == 0x7F) {
        bail!("route path '{path}' cannot contain control characters");
    }
    if let Some(star_pos) = path.find('*')
        && star_pos != path.len() - 1
    {
        bail!("route path '{path}': wildcard '*' is only allowed as a trailing suffix");
    }
    Ok(())
}

pub fn validate_chaos_route(route: &ChaosRoute) -> Result<()> {
    validate_route_pattern(&route.path)?;
    if !(100..=599).contains(&route.status) {
        bail!("status must be 100..=599, got {}", route.status);
    }
    if route.body.is_some() && route.body_text.is_some() {
        bail!("body and body_text are mutually exclusive");
    }
    validate_response_headers(&route.headers)?;
    Ok(())
}

pub fn validate_chaos_callback(cb: &ChaosCallback) -> Result<()> {
    if cb.service.trim().is_empty() {
        bail!("callback.service cannot be empty");
    }
    if !cb.path.starts_with('/') || cb.path.bytes().any(|b| b <= 0x1F || b == 0x7F) {
        bail!(
            "callback.path '{}' must start with '/' and contain no control characters",
            cb.path
        );
    }
    if cb.body.is_some() && cb.body_text.is_some() {
        bail!("callback body and body_text are mutually exclusive");
    }
    for (k, v) in &cb.headers {
        env_guard::validate_header_structure(k, v).context("callback header")?;
    }
    Ok(())
}

pub fn validate_chaos_fault(fault: &ChaosFault) -> Result<()> {
    validate_chaos_fault_depth(fault, 0)
}

fn validate_chaos_fault_depth(fault: &ChaosFault, depth: usize) -> Result<()> {
    if depth > MAX_FAULT_NESTING {
        bail!("fault nesting exceeds maximum depth ({MAX_FAULT_NESTING})");
    }
    match fault {
        ChaosFault::Normal | ChaosFault::Drop => Ok(()),
        ChaosFault::Status {
            status,
            body,
            body_text,
            headers,
        } => {
            if !(100..=599).contains(status) {
                bail!("fault status must be 100..=599, got {status}");
            }
            if body.is_some() && body_text.is_some() {
                bail!("fault status: body and body_text are mutually exclusive");
            }
            validate_response_headers(headers)?;
            Ok(())
        }
        ChaosFault::Delay { delay_ms, inner } => {
            if !(1..=MAX_CHAOS_DELAY_MS).contains(delay_ms) {
                bail!("fault delay_ms must be 1..={MAX_CHAOS_DELAY_MS}, got {delay_ms}");
            }
            if let Some(inner_fault) = inner {
                validate_chaos_fault_depth(inner_fault, depth + 1)?;
            }
            Ok(())
        }
        ChaosFault::TimeoutAfterAccept { hold_ms, callback } => {
            if *hold_ms > MAX_CHAOS_DELAY_MS {
                bail!("fault hold_ms must be 0..={MAX_CHAOS_DELAY_MS}, got {hold_ms}");
            }
            if let Some(cb) = callback {
                validate_chaos_callback(cb)?;
            }
            Ok(())
        }
        ChaosFault::Duplicate {
            times,
            delay_between_ms,
            callback,
        } => {
            if !(MIN_DUPLICATE_TIMES..=MAX_DUPLICATE_TIMES).contains(times) {
                bail!(
                    "fault duplicate times must be {MIN_DUPLICATE_TIMES}..={MAX_DUPLICATE_TIMES}, got {times}"
                );
            }
            if let Some(ms) = delay_between_ms
                && *ms > MAX_CHAOS_DELAY_MS
            {
                bail!(
                    "fault duplicate delay_between_ms must be 0..={MAX_CHAOS_DELAY_MS}, got {ms}"
                );
            }
            validate_chaos_callback(callback)?;
            Ok(())
        }
        ChaosFault::Reorder {
            buffer_size,
            order,
            callback,
        } => {
            if !(MIN_REORDER_BUFFER..=MAX_REORDER_BUFFER).contains(buffer_size) {
                bail!(
                    "fault reorder buffer_size must be {MIN_REORDER_BUFFER}..={MAX_REORDER_BUFFER}, got {buffer_size}"
                );
            }
            if let Some(ord) = order {
                validate_reorder_permutation(ord, *buffer_size)?;
            }
            if let Some(cb) = callback {
                validate_chaos_callback(cb)?;
            }
            Ok(())
        }
    }
}

/// Validates that `order` is an exact permutation of `0..expected_len`.
pub fn validate_reorder_permutation(order: &[usize], expected_len: usize) -> Result<()> {
    if order.len() != expected_len {
        bail!(
            "reorder order length ({}) must equal expected size ({expected_len})",
            order.len()
        );
    }
    let mut seen = BTreeSet::new();
    for &idx in order {
        if idx >= expected_len || !seen.insert(idx) {
            bail!("reorder order {order:?} must be a valid permutation of 0..{expected_len}");
        }
    }
    Ok(())
}

fn validate_response_headers(headers: &BTreeMap<String, String>) -> Result<()> {
    for (k, v) in headers {
        if k.trim().is_empty()
            || !k
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            bail!("invalid response header name '{k}'");
        }
        let lower = k.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "content-length" | "transfer-encoding" | "connection"
        ) {
            bail!("response header '{k}' is managed by the chaos HTTP server");
        }
        if v.bytes().any(|b| b < 0x20 || b == 0x7F) {
            bail!("response header '{k}' value cannot contain control characters");
        }
    }
    Ok(())
}

// -----------------------------------------------------------------------------
// Runtime state & handles
// -----------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct ActiveFaultRule {
    route_path: Option<String>,
    fault: ChaosFault,
    skip_calls: usize,
    for_calls: Option<usize>,
    matched_calls: usize,
}

#[derive(Debug, Clone)]
struct RenderedCallback {
    service: String,
    method: HttpMethod,
    path: String,
    headers: Vec<(String, String)>,
    body_bytes: Option<Vec<u8>>,
    content_type: Option<String>,
}

struct ChaosState {
    routes: Vec<ChaosRoute>,
    rules: Vec<ActiveFaultRule>,
    calls: Vec<ChaosCallRecord>,
    call_counter: usize,
    reorder_buffer: Vec<RenderedCallback>,
    reorder_config: Option<(usize, Option<Vec<usize>>)>,
    delivery_counter: usize,
}

struct ChaosServerInner {
    name: String,
    port: u16,
    env_var: Option<String>,
    url: String,
    allow_non_loopback_services: bool,
    state: Mutex<ChaosState>,
    service_urls: RwLock<BTreeMap<String, String>>,
    shutdown_flag: AtomicBool,
    shutdown_signal: (Mutex<bool>, Condvar),
    in_flight_callbacks: (Mutex<usize>, Condvar),
    worker_threads: Mutex<Vec<JoinHandle<()>>>,
}

/// Cloneable control handle to a live loopback chaos provider.
///
/// Does not own the server's lifetime; the server stays alive until its owning
/// [`RunningChaosProviders`] guard is dropped.
#[derive(Clone)]
pub struct ChaosProviderHandle {
    inner: Arc<ChaosServerInner>,
}

impl std::fmt::Debug for ChaosProviderHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChaosProviderHandle")
            .field("name", &self.inner.name)
            .field("port", &self.inner.port)
            .field("url", &self.inner.url)
            .finish()
    }
}

/// RAII owner of all active chaos provider servers for one run.
///
/// Dropping signals shutdown, wakes every accept loop and sleeping fault thread,
/// joins all threads, and releases every bound loopback port.
pub struct RunningChaosProviders {
    servers: Vec<RunningChaosServer>,
}

struct RunningChaosServer {
    inner: Arc<ChaosServerInner>,
    accept_thread: Option<JoinHandle<()>>,
}

impl Drop for RunningChaosServer {
    fn drop(&mut self) {
        self.inner.shutdown_flag.store(true, Ordering::SeqCst);
        {
            let (lock, cv) = &self.inner.shutdown_signal;
            let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
            *stopped = true;
            cv.notify_all();
        }
        // Wake the blocking `TcpListener::accept` on loopback so it exits immediately.
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, self.inner.port));
        let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(250));

        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }

        // Join all connection and callback worker threads so none outlive the run.
        let workers = {
            let mut guard = self
                .inner
                .worker_threads
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for worker in workers {
            let _ = worker.join();
        }
    }
}

impl RunningChaosProviders {
    /// Returns `env_var -> http://127.0.0.1:<port>` bindings to inject into target services.
    pub fn env_vars(&self) -> BTreeMap<String, String> {
        self.servers
            .iter()
            .filter_map(|s| Some((s.inner.env_var.clone()?, s.inner.url.clone())))
            .collect()
    }

    /// Returns metadata records for all running chaos providers.
    pub fn records(&self) -> Vec<ChaosRecord> {
        self.servers
            .iter()
            .map(|s| ChaosRecord {
                name: s.inner.name.clone(),
                port: s.inner.port,
                env_var: s.inner.env_var.clone(),
                url: s.inner.url.clone(),
            })
            .collect()
    }

    /// Returns a map of provider name -> [`ChaosProviderHandle`] for `RunTarget`.
    pub fn handles(&self) -> BTreeMap<String, ChaosProviderHandle> {
        self.servers
            .iter()
            .map(|s| {
                (
                    s.inner.name.clone(),
                    ChaosProviderHandle {
                        inner: Arc::clone(&s.inner),
                    },
                )
            })
            .collect()
    }

    /// Updates the declared service name -> loopback base URL table on every chaos server
    /// (called once target services have been resolved/started).
    pub fn set_service_urls(&self, urls: &BTreeMap<String, String>) {
        for srv in &self.servers {
            let mut guard = srv
                .inner
                .service_urls
                .write()
                .unwrap_or_else(|e| e.into_inner());
            *guard = urls.clone();
        }
    }

    /// Returns `true` when there are no running chaos providers.
    pub fn is_empty(&self) -> bool {
        self.servers.is_empty()
    }
}

/// Merges project-level and spec-level chaos provider configs (spec overrides project on same name).
pub fn merge_chaos_configs(
    project: &[ChaosProviderConfig],
    spec: &[ChaosProviderConfig],
) -> Vec<ChaosProviderConfig> {
    let mut merged: BTreeMap<String, ChaosProviderConfig> = BTreeMap::new();
    for cfg in project {
        merged.insert(cfg.name.clone(), cfg.clone());
    }
    for cfg in spec {
        merged.insert(cfg.name.clone(), cfg.clone());
    }
    merged.into_values().collect()
}

/// Starts all configured chaos providers on loopback (`127.0.0.1:<port>` or `127.0.0.1:0`).
pub fn start_chaos_providers<F>(
    configs: &[ChaosProviderConfig],
    env_guard_cfg: &EnvGuardConfig,
    resolve_port: F,
    evidence_dir: Option<&Path>,
) -> Result<RunningChaosProviders>
where
    F: Fn(u16) -> Result<u16>,
{
    let mut running = RunningChaosProviders {
        servers: Vec::with_capacity(configs.len()),
    };

    for cfg in configs {
        validate_chaos_provider(cfg)?;
        validate_chaos_provider_env(cfg, env_guard_cfg)?;

        let bind_port = match cfg.port {
            Some(base) => resolve_port(base)
                .with_context(|| format!("chaos provider '{}': port resolution", cfg.name))?,
            None => 0,
        };
        let bind_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, bind_port));
        let listener = TcpListener::bind(bind_addr).with_context(|| {
            format!(
                "chaos provider '{}': failed to bind loopback {}",
                cfg.name, bind_addr
            )
        })?;
        let actual_port = listener
            .local_addr()
            .context("failed to read chaos provider local_addr")?
            .port();
        let url = format!("http://127.0.0.1:{actual_port}");

        let inner = Arc::new(ChaosServerInner {
            name: cfg.name.clone(),
            port: actual_port,
            env_var: cfg.env_var.clone(),
            url,
            allow_non_loopback_services: env_guard_cfg.allow_non_loopback_services,
            state: Mutex::new(ChaosState {
                routes: cfg.routes.clone(),
                rules: Vec::new(),
                calls: Vec::new(),
                call_counter: 0,
                reorder_buffer: Vec::new(),
                reorder_config: None,
                delivery_counter: 0,
            }),
            service_urls: RwLock::new(BTreeMap::new()),
            shutdown_flag: AtomicBool::new(false),
            shutdown_signal: (Mutex::new(false), Condvar::new()),
            in_flight_callbacks: (Mutex::new(0), Condvar::new()),
            worker_threads: Mutex::new(Vec::new()),
        });

        let accept_inner = Arc::clone(&inner);
        let thread_name = format!("anabasis-chaos-{}", cfg.name);
        let accept_thread = std::thread::Builder::new()
            .name(thread_name)
            .spawn(move || accept_loop(listener, accept_inner))
            .with_context(|| {
                format!(
                    "chaos provider '{}': failed to spawn accept thread",
                    cfg.name
                )
            })?;

        running.servers.push(RunningChaosServer {
            inner,
            accept_thread: Some(accept_thread),
        });
    }

    if let Some(dir) = evidence_dir
        && !running.servers.is_empty()
    {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("failed to create evidence dir {}", dir.display()))?;
        std::fs::write(
            dir.join("chaos-providers.json"),
            serde_json::to_string_pretty(&running.records())?,
        )?;
    }

    Ok(running)
}

// -----------------------------------------------------------------------------
// Public control API (`ChaosProviderHandle`)
// -----------------------------------------------------------------------------

impl ChaosProviderHandle {
    pub fn name(&self) -> &str {
        &self.inner.name
    }

    pub fn port(&self) -> u16 {
        self.inner.port
    }

    pub fn url(&self) -> &str {
        &self.inner.url
    }

    pub fn env_var(&self) -> Option<&str> {
        self.inner.env_var.as_deref()
    }

    pub fn record(&self) -> ChaosRecord {
        ChaosRecord {
            name: self.inner.name.clone(),
            port: self.inner.port,
            env_var: self.inner.env_var.clone(),
            url: self.inner.url.clone(),
        }
    }

    /// Returns `true` if the loopback TCP listener is accepting connections.
    pub fn is_alive(&self) -> bool {
        if self.inner.shutdown_flag.load(Ordering::SeqCst) {
            return false;
        }
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, self.inner.port));
        TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok()
    }

    /// Updates the service name -> base URL map on this provider (useful in unit tests).
    pub fn set_service_urls(&self, urls: BTreeMap<String, String>) {
        let mut guard = self
            .inner
            .service_urls
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *guard = urls;
    }

    /// Installs or replaces a programmable fault rule.
    ///
    /// - `route_path`: if `Some`, scopes this rule to matching paths (exact or trailing `*`);
    ///   if `None`, installs as the default provider-wide rule.
    /// - `skip_calls`: number of matching calls allowed through normally before the fault activates.
    /// - `for_calls`: if `Some(n)`, applies the fault for `n` matching calls then reverts to `Normal`.
    pub fn set_fault(
        &self,
        fault: ChaosFault,
        route_path: Option<String>,
        skip_calls: usize,
        for_calls: Option<usize>,
    ) -> Result<()> {
        validate_chaos_fault(&fault)?;
        if let Some(rp) = &route_path {
            validate_route_pattern(rp)?;
        }
        if for_calls == Some(0) {
            bail!("for_calls must be >= 1 when specified");
        }

        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        st.rules.retain(|r| r.route_path != route_path);
        st.rules.push(ActiveFaultRule {
            route_path,
            fault,
            skip_calls,
            for_calls,
            matched_calls: 0,
        });
        st.reorder_config = st.rules.iter().rev().find_map(|r| match &r.fault {
            ChaosFault::Reorder {
                buffer_size, order, ..
            } => Some((*buffer_size, order.clone())),
            _ => None,
        });
        Ok(())
    }

    /// Resets all fault rules to `Normal`, clears buffered callbacks, and optionally clears
    /// the recorded call history when `clear_calls` is `true`.
    pub fn reset(&self, clear_calls: bool) {
        self.wait_for_in_flight_callbacks(Duration::from_secs(5));
        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        st.rules.clear();
        st.reorder_buffer.clear();
        st.reorder_config = None;
        if clear_calls {
            st.calls.clear();
            st.call_counter = 0;
        }
    }

    /// Flushes all callbacks accumulated in the `Reorder` buffer, delivering them in reverse
    /// order (or the configured `order` permutation when lengths match).
    pub fn flush(&self) -> Result<DeliverySummary> {
        self.wait_for_in_flight_callbacks(Duration::from_secs(5));
        let (items, order_opt) = {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let drained = std::mem::take(&mut st.reorder_buffer);
            let order_opt = st.reorder_config.as_ref().and_then(|(_, ord)| ord.clone());
            (drained, order_opt)
        };
        let ordered = apply_reorder(items, order_opt.as_deref());
        let deliveries = ordered
            .into_iter()
            .map(|cb| deliver_rendered_callback(&self.inner, &cb))
            .collect::<Vec<_>>();
        Ok(summarize_deliveries(deliveries, 0))
    }

    /// Manually delivers one or more callbacks against declared local services.
    ///
    /// Supports:
    /// - `duplicate`: repeat each callback `times` (`2..=5`) with optional `delay_between_ms`.
    /// - `reorder` / `order`: deliver multiple callbacks in reverse order or declared permutation.
    /// - Stateful `Reorder` fault buffer: when a single callback is delivered with no explicit
    ///   `duplicate`/`reorder`/`order` override and the provider currently has an active
    ///   `Reorder` fault configured, the callback is buffered until `buffer_size` is reached
    ///   (auto-flushing in reordered sequence) or [`ChaosProviderHandle::flush`] is called.
    pub fn deliver(
        &self,
        callbacks: &[ChaosCallback],
        duplicate: Option<usize>,
        delay_between_ms: Option<u64>,
        reorder: bool,
        order: Option<&[usize]>,
    ) -> Result<DeliverySummary> {
        if callbacks.is_empty() {
            bail!("deliver requires at least one callback");
        }
        for cb in callbacks {
            validate_chaos_callback(cb)?;
        }
        if let Some(times) = duplicate
            && !(MIN_DUPLICATE_TIMES..=MAX_DUPLICATE_TIMES).contains(&times)
        {
            bail!(
                "deliver duplicate must be {MIN_DUPLICATE_TIMES}..={MAX_DUPLICATE_TIMES}, got {times}"
            );
        }
        if let Some(ms) = delay_between_ms
            && ms > MAX_CHAOS_DELAY_MS
        {
            bail!("deliver delay_between_ms must be 0..={MAX_CHAOS_DELAY_MS}, got {ms}");
        }

        // Render all callbacks using the sequential delivery index.
        let mut rendered = Vec::with_capacity(callbacks.len());
        {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            for cb in callbacks {
                st.delivery_counter += 1;
                let idx = st.delivery_counter;
                rendered.push(render_callback(cb, &Value::Null, idx)?);
            }
        }

        // Stateful reorder buffer path: single callback when a Reorder fault is active
        // and no one-shot duplicate/reorder/order override was passed on the step itself.
        let has_override = duplicate.is_some() || reorder || order.is_some();
        if rendered.len() == 1 && !has_override {
            let single = rendered.remove(0);
            let maybe_batch = {
                let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some((buf_size, ord_opt)) = st.reorder_config.clone() {
                    st.reorder_buffer.push(single);
                    if st.reorder_buffer.len() >= buf_size {
                        let batch: Vec<_> = st.reorder_buffer.drain(..buf_size).collect();
                        let remaining = st.reorder_buffer.len();
                        Some((Some(apply_reorder(batch, ord_opt.as_deref())), remaining))
                    } else {
                        let remaining = st.reorder_buffer.len();
                        Some((None, remaining))
                    }
                } else {
                    rendered.push(single);
                    None
                }
            };
            if let Some((flush_batch, buffered)) = maybe_batch {
                return match flush_batch {
                    Some(items) => {
                        let deliveries = items
                            .into_iter()
                            .map(|cb| deliver_rendered_callback(&self.inner, &cb))
                            .collect::<Vec<_>>();
                        Ok(summarize_deliveries(deliveries, buffered))
                    }
                    None => Ok(DeliverySummary {
                        delivered: 0,
                        failed: 0,
                        buffered,
                        deliveries: Vec::new(),
                    }),
                };
            }
        }

        // Apply optional explicit reorder/permutation.
        if let Some(ord) = order {
            validate_reorder_permutation(ord, rendered.len())?;
            rendered = apply_reorder(rendered, Some(ord));
        } else if reorder {
            rendered.reverse();
        }

        // Apply optional duplication.
        let repeat = duplicate.unwrap_or(1);
        let mut expanded = Vec::with_capacity(rendered.len() * repeat);
        for item in rendered {
            for _ in 0..repeat {
                expanded.push(item.clone());
            }
        }

        let mut deliveries = Vec::with_capacity(expanded.len());
        let delay = delay_between_ms.unwrap_or(0);
        for (idx, item) in expanded.into_iter().enumerate() {
            if idx > 0
                && delay > 0
                && !interruptible_sleep(&self.inner, Duration::from_millis(delay))
            {
                break;
            }
            deliveries.push(deliver_rendered_callback(&self.inner, &item));
        }

        let buffered = {
            let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            st.reorder_buffer.len()
        };

        Ok(summarize_deliveries(deliveries, buffered))
    }

    /// Returns the raw inspect snapshot (`{ provider, url, count, buffered_callbacks, calls }`)
    /// after waiting briefly for any in-flight background callbacks to complete.
    pub fn inspect_raw(&self) -> Value {
        self.wait_for_in_flight_callbacks(Duration::from_secs(5));
        let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        json!({
            "provider": self.inner.name,
            "url": self.inner.url,
            "count": st.calls.len(),
            "buffered_callbacks": st.reorder_buffer.len(),
            "calls": st.calls,
        })
    }

    /// Returns the inspect snapshot passed through the single-exit [`crate::redact::value`]
    /// sanitizer (safe for writing to `steps.jsonl` evidence).
    pub fn inspect_redacted(&self, secrets: &[String]) -> Value {
        redact::value(&self.inspect_raw(), secrets)
    }

    /// Returns a cloned copy of all recorded calls.
    pub fn calls(&self) -> Vec<ChaosCallRecord> {
        self.wait_for_in_flight_callbacks(Duration::from_secs(5));
        let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        st.calls.clone()
    }

    fn wait_for_in_flight_callbacks(&self, timeout: Duration) {
        let (lock, cv) = &self.inner.in_flight_callbacks;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if *guard == 0 {
            return;
        }
        let _ = cv.wait_timeout_while(guard, timeout, |count| *count > 0);
    }
}

// -----------------------------------------------------------------------------
// Pure-Rust HTTP/1.1 loopback accept loop & request handling
// -----------------------------------------------------------------------------

fn accept_loop(listener: TcpListener, inner: Arc<ChaosServerInner>) {
    while !inner.shutdown_flag.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _peer)) => {
                if inner.shutdown_flag.load(Ordering::SeqCst) {
                    let _ = stream.shutdown(Shutdown::Both);
                    break;
                }
                let conn_inner = Arc::clone(&inner);
                if let Ok(handle) = std::thread::Builder::new()
                    .name(format!("anabasis-chaos-conn-{}", inner.name))
                    .spawn(move || handle_connection(stream, conn_inner))
                {
                    let mut workers = inner
                        .worker_threads
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    workers.retain(|h| !h.is_finished());
                    workers.push(handle);
                }
            }
            Err(_) => {
                if inner.shutdown_flag.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

struct ParsedHttpRequest {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Value,
}

fn handle_connection(stream: TcpStream, inner: Arc<ChaosServerInner>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let Ok(mut write_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);

    let Some(req) = read_http_request(&mut reader) else {
        return;
    };

    // Evaluate active fault rule and matching route under lock, then immediately release lock
    // before any sleep or outbound callback HTTP call.
    let (call_index, chosen_fault, matched_route) = {
        let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
        st.call_counter = st.call_counter.saturating_add(1);
        let idx = st.call_counter;
        let path_no_query = strip_query(&req.path);
        let fault = select_fault_for_path(&mut st.rules, path_no_query);
        let route = find_matching_route(&st.routes, &req.method, path_no_query).cloned();
        (idx, fault, route)
    };

    execute_fault_for_request(
        &inner,
        &mut write_stream,
        req,
        call_index,
        chosen_fault,
        matched_route.as_ref(),
    );
}

fn execute_fault_for_request(
    inner: &Arc<ChaosServerInner>,
    stream: &mut TcpStream,
    req: ParsedHttpRequest,
    call_index: usize,
    fault: ChaosFault,
    route: Option<&ChaosRoute>,
) {
    let fault_label = fault.kind_name();
    let timestamp_ms = now_epoch_ms();

    // Unwrap nested Delay faults deterministically while staying interruptible on Drop.
    let mut active = fault;
    while let ChaosFault::Delay {
        delay_ms,
        inner: next,
    } = active
    {
        if !interruptible_sleep(inner, Duration::from_millis(delay_ms)) {
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }
        active = next.map(|b| *b).unwrap_or(ChaosFault::Normal);
    }

    match active {
        ChaosFault::Normal => {
            let (status, headers, body_bytes) = build_route_response(route, &req.path);
            let accepted = status < 400;
            record_call(
                inner,
                req,
                call_index,
                accepted,
                fault_label,
                Some(status),
                timestamp_ms,
            );
            let _ = write_http_response(stream, status, &headers, &body_bytes);
        }
        ChaosFault::Status {
            status,
            body,
            body_text,
            headers,
        } => {
            let (resp_headers, body_bytes) =
                build_body_and_headers(body.as_ref(), body_text.as_deref(), &headers);
            let accepted = status < 400;
            record_call(
                inner,
                req,
                call_index,
                accepted,
                fault_label,
                Some(status),
                timestamp_ms,
            );
            let _ = write_http_response(stream, status, &resp_headers, &body_bytes);
        }
        ChaosFault::Drop => {
            record_call(
                inner,
                req,
                call_index,
                false,
                fault_label,
                None,
                timestamp_ms,
            );
            let _ = stream.shutdown(Shutdown::Both);
        }
        ChaosFault::TimeoutAfterAccept { hold_ms, callback } => {
            let req_body = req.body.clone();
            // Record accepted: true immediately (simulating provider persisted the operation).
            record_call(
                inner,
                req,
                call_index,
                true,
                fault_label,
                None,
                timestamp_ms,
            );

            if let Some(cb) = callback
                && let Ok(rendered) = render_callback(&cb, &req_body, call_index)
            {
                spawn_background_callback(inner, vec![rendered], 0);
            }

            if hold_ms > 0 {
                let _ = interruptible_sleep(inner, Duration::from_millis(hold_ms));
            }
            // Close socket without sending any HTTP response bytes.
            let _ = stream.shutdown(Shutdown::Both);
        }
        ChaosFault::Duplicate {
            times,
            delay_between_ms,
            callback,
        } => {
            let req_body = req.body.clone();
            let (status, headers, body_bytes) = build_route_response(route, &req.path);
            record_call(
                inner,
                req,
                call_index,
                true,
                fault_label,
                Some(status),
                timestamp_ms,
            );
            let _ = write_http_response(stream, status, &headers, &body_bytes);

            if let Ok(rendered) = render_callback(&callback, &req_body, call_index) {
                let batch = vec![rendered; times];
                spawn_background_callback(inner, batch, delay_between_ms.unwrap_or(0));
            }
        }
        ChaosFault::Reorder {
            buffer_size,
            order,
            callback,
        } => {
            let req_body = req.body.clone();
            let (status, headers, body_bytes) = build_route_response(route, &req.path);
            record_call(
                inner,
                req,
                call_index,
                true,
                fault_label,
                Some(status),
                timestamp_ms,
            );
            let _ = write_http_response(stream, status, &headers, &body_bytes);

            if let Some(cb) = callback
                && let Ok(rendered) = render_callback(&cb, &req_body, call_index)
            {
                let flush_batch = {
                    let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.reorder_config = Some((buffer_size, order.clone()));
                    st.reorder_buffer.push(rendered);
                    if st.reorder_buffer.len() >= buffer_size {
                        let batch: Vec<_> = st.reorder_buffer.drain(..buffer_size).collect();
                        Some(apply_reorder(batch, order.as_deref()))
                    } else {
                        None
                    }
                };
                if let Some(items) = flush_batch {
                    spawn_background_callback(inner, items, 0);
                }
            }
        }
        ChaosFault::Delay { .. } => unreachable!("all Delay layers unwrapped above"),
    }
}

fn record_call(
    inner: &ChaosServerInner,
    req: ParsedHttpRequest,
    index: usize,
    accepted: bool,
    fault_applied: String,
    responded_status: Option<u16>,
    timestamp_ms: u64,
) {
    let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
    st.calls.push(ChaosCallRecord {
        index,
        method: req.method,
        path: req.path,
        headers: req.headers,
        body: req.body,
        accepted,
        fault_applied,
        responded_status,
        timestamp_ms,
    });
}

fn spawn_background_callback(
    inner: &Arc<ChaosServerInner>,
    batch: Vec<RenderedCallback>,
    delay_between_ms: u64,
) {
    {
        let (lock, _) = &inner.in_flight_callbacks;
        let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
        *count += 1;
    }
    let cb_inner = Arc::clone(inner);
    let spawned = std::thread::Builder::new()
        .name(format!("anabasis-chaos-cb-{}", inner.name))
        .spawn(move || {
            struct FlightGuard(Arc<ChaosServerInner>);
            impl Drop for FlightGuard {
                fn drop(&mut self) {
                    let (lock, cv) = &self.0.in_flight_callbacks;
                    let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
                    *count = count.saturating_sub(1);
                    cv.notify_all();
                }
            }
            let _guard = FlightGuard(Arc::clone(&cb_inner));
            for (idx, item) in batch.into_iter().enumerate() {
                if idx > 0
                    && delay_between_ms > 0
                    && !interruptible_sleep(&cb_inner, Duration::from_millis(delay_between_ms))
                {
                    break;
                }
                let _ = deliver_rendered_callback(&cb_inner, &item);
            }
        });

    match spawned {
        Ok(handle) => {
            let mut workers = inner
                .worker_threads
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            workers.retain(|h| !h.is_finished());
            workers.push(handle);
        }
        Err(_) => {
            let (lock, cv) = &inner.in_flight_callbacks;
            let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
            *count = count.saturating_sub(1);
            cv.notify_all();
        }
    }
}

/// Sleeps for `dur` unless shutdown is signaled; returns `true` if the full duration elapsed.
fn interruptible_sleep(inner: &ChaosServerInner, dur: Duration) -> bool {
    let (lock, cv) = &inner.shutdown_signal;
    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if *guard {
        return false;
    }
    let deadline = Instant::now() + dur;
    let mut current = guard;
    while !*current {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return true;
        };
        if remaining.is_zero() {
            return true;
        }
        let (next_guard, timeout_res) = cv
            .wait_timeout(current, remaining)
            .unwrap_or_else(|e| e.into_inner());
        current = next_guard;
        if timeout_res.timed_out() {
            return !*current;
        }
    }
    false
}

fn select_fault_for_path(rules: &mut [ActiveFaultRule], path: &str) -> ChaosFault {
    // Prefer the most specific matching rule (explicit `route_path` first, then global `None`).
    let rule_idx = rules
        .iter()
        .position(|r| {
            r.route_path
                .as_deref()
                .is_some_and(|pat| path_matches_pattern(pat, path))
        })
        .or_else(|| rules.iter().position(|r| r.route_path.is_none()));

    let Some(idx) = rule_idx else {
        return ChaosFault::Normal;
    };
    let rule = &mut rules[idx];
    let call_num = rule.matched_calls;
    rule.matched_calls = rule.matched_calls.saturating_add(1);

    if call_num < rule.skip_calls {
        return ChaosFault::Normal;
    }
    let active_idx = call_num - rule.skip_calls;
    if let Some(limit) = rule.for_calls
        && active_idx >= limit
    {
        return ChaosFault::Normal;
    }
    rule.fault.clone()
}

fn find_matching_route<'a>(
    routes: &'a [ChaosRoute],
    method: &str,
    path: &str,
) -> Option<&'a ChaosRoute> {
    routes.iter().find(|r| {
        let method_ok = r
            .method
            .is_none_or(|m| http_method_str(m).eq_ignore_ascii_case(method));
        method_ok && path_matches_pattern(&r.path, path)
    })
}

fn path_matches_pattern(pattern: &str, path: &str) -> bool {
    if let Some(prefix) = pattern.strip_suffix('*') {
        path.starts_with(prefix)
    } else {
        path == pattern
    }
}

fn strip_query(target: &str) -> &str {
    target.split_once('?').map_or(target, |(p, _)| p)
}

fn http_method_str(m: HttpMethod) -> &'static str {
    match m {
        HttpMethod::Get => "GET",
        HttpMethod::Post => "POST",
        HttpMethod::Put => "PUT",
        HttpMethod::Patch => "PATCH",
        HttpMethod::Delete => "DELETE",
        HttpMethod::Options => "OPTIONS",
    }
}

fn build_route_response(
    route: Option<&ChaosRoute>,
    req_path: &str,
) -> (u16, Vec<(String, String)>, Vec<u8>) {
    match route {
        Some(r) => {
            let (headers, body) =
                build_body_and_headers(r.body.as_ref(), r.body_text.as_deref(), &r.headers);
            (r.status, headers, body)
        }
        None => {
            let fallback = json!({ "error": "not_found", "path": req_path });
            let (headers, body) = build_body_and_headers(Some(&fallback), None, &BTreeMap::new());
            (404, headers, body)
        }
    }
}

fn build_body_and_headers(
    body: Option<&Value>,
    body_text: Option<&str>,
    extra_headers: &BTreeMap<String, String>,
) -> (Vec<(String, String)>, Vec<u8>) {
    let mut headers: Vec<(String, String)> = extra_headers
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let has_ct = headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("content-type"));

    let bytes = if let Some(val) = body {
        if !has_ct {
            headers.push(("Content-Type".into(), "application/json".into()));
        }
        serde_json::to_vec(val).unwrap_or_default()
    } else if let Some(text) = body_text {
        if !has_ct {
            headers.push(("Content-Type".into(), "text/plain; charset=utf-8".into()));
        }
        text.as_bytes().to_vec()
    } else {
        Vec::new()
    };
    (headers, bytes)
}

fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
) -> std::io::Result<()> {
    let reason = status_reason(status);
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in headers {
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    if !body.is_empty() {
        stream.write_all(body)?;
    }
    stream.flush()?;
    let _ = stream.shutdown(Shutdown::Write);
    Ok(())
}

fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Status",
    }
}

fn read_http_request<R: BufRead>(reader: &mut R) -> Option<ParsedHttpRequest> {
    let mut total_header_bytes = 0usize;
    let req_line = read_bounded_line(reader, MAX_REQUEST_HEADER_BYTES)?;
    total_header_bytes += req_line.len();
    let trimmed = req_line.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = trimmed.split_whitespace();
    let method = parts.next()?.to_ascii_uppercase();
    let path = parts.next()?.to_string();

    let mut headers = BTreeMap::new();
    let mut content_length: Option<usize> = None;
    let mut chunked = false;

    loop {
        let remaining = MAX_REQUEST_HEADER_BYTES.saturating_sub(total_header_bytes);
        if remaining == 0 {
            return None;
        }
        let line = read_bounded_line(reader, remaining)?;
        total_header_bytes += line.len();
        if line == "\r\n" || line == "\n" || line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "content-length" {
                content_length = val.parse::<usize>().ok();
            } else if key == "transfer-encoding" && val.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            }
            headers
                .entry(key)
                .and_modify(|existing: &mut String| {
                    existing.push_str(", ");
                    existing.push_str(&val);
                })
                .or_insert(val);
        }
    }

    let raw_body = if chunked {
        read_chunked_body(reader, MAX_REQUEST_BODY_BYTES)?
    } else if let Some(len) = content_length {
        if len > MAX_REQUEST_BODY_BYTES {
            return None;
        }
        let mut buf = vec![0u8; len];
        if len > 0 {
            reader.read_exact(&mut buf).ok()?;
        }
        buf
    } else {
        Vec::new()
    };

    let body = if raw_body.is_empty() {
        Value::Null
    } else {
        match serde_json::from_slice::<Value>(&raw_body) {
            Ok(v) => v,
            Err(_) => Value::String(String::from_utf8_lossy(&raw_body).into_owned()),
        }
    };

    Some(ParsedHttpRequest {
        method,
        path,
        headers,
        body,
    })
}

fn read_bounded_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> Option<String> {
    let mut buf = Vec::new();
    let n = reader
        .take(max_bytes as u64)
        .read_until(b'\n', &mut buf)
        .ok()?;
    if n == 0 {
        return None;
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn read_chunked_body<R: BufRead>(reader: &mut R, max_bytes: usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let size_line = read_bounded_line(reader, 1024)?;
        let size_hex = size_line.trim().split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(size_hex, 16).ok()?;
        if chunk_len == 0 {
            // Drain trailing headers until empty line.
            while let Some(line) = read_bounded_line(reader, 4096) {
                if line == "\r\n" || line == "\n" {
                    break;
                }
            }
            break;
        }
        if out.len().saturating_add(chunk_len) > max_bytes {
            return None;
        }
        let start = out.len();
        out.resize(start + chunk_len, 0);
        reader.read_exact(&mut out[start..]).ok()?;
        // Consume CRLF after chunk payload.
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf).ok()?;
    }
    Some(out)
}

// -----------------------------------------------------------------------------
// Callback template rendering & loopback HTTP delivery
// -----------------------------------------------------------------------------

fn render_callback(
    cb: &ChaosCallback,
    request_body: &Value,
    call_index: usize,
) -> Result<RenderedCallback> {
    let path = render_callback_str(&cb.path, request_body, call_index)?;
    if !path.starts_with('/') || path.bytes().any(|b| b <= 0x1F || b == 0x7F) {
        bail!("rendered callback path '{path}' must start with '/' and contain no control chars");
    }

    let mut headers = Vec::with_capacity(cb.headers.len());
    for (k, v) in &cb.headers {
        let rendered_val = render_callback_str(v, request_body, call_index)?;
        headers.push((k.clone(), rendered_val));
    }

    let has_ct = headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("content-type"));

    let (body_bytes, content_type) = match (&cb.body, &cb.body_text) {
        (Some(val), None) => {
            let rendered_val = render_callback_json(val, request_body, call_index)?;
            let ct = (!has_ct).then(|| "application/json".to_string());
            (Some(serde_json::to_vec(&rendered_val)?), ct)
        }
        (None, Some(text)) => {
            let rendered_text = render_callback_str(text, request_body, call_index)?;
            let ct = (!has_ct).then(|| "text/plain; charset=utf-8".to_string());
            (Some(rendered_text.into_bytes()), ct)
        }
        (None, None) => (None, None),
        (Some(_), Some(_)) => bail!("callback body and body_text are mutually exclusive"),
    };

    Ok(RenderedCallback {
        service: cb.service.clone(),
        method: cb.method,
        path,
        headers,
        body_bytes,
        content_type,
    })
}

fn render_callback_str(input: &str, request_body: &Value, call_index: usize) -> Result<String> {
    let with_idx = input.replace(CALL_INDEX_PLACEHOLDER, &call_index.to_string());
    let mut missing: Option<String> = None;
    let rendered = REQUEST_BODY_PLACEHOLDER_RE.replace_all(&with_idx, |caps: &regex::Captures| {
        let subpath = caps.get(1).map_or("", |m| m.as_str());
        match json_match::lookup(request_body, subpath) {
            Some(Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
            None => {
                missing.get_or_insert_with(|| {
                    if subpath.is_empty() {
                        "request.body".to_string()
                    } else {
                        format!("request.body.{subpath}")
                    }
                });
                String::new()
            }
        }
    });
    if let Some(path) = missing {
        bail!("callback placeholder '{{{{{path}}}}}' not found in incoming request body");
    }
    Ok(rendered.into_owned())
}

fn render_callback_json(val: &Value, request_body: &Value, call_index: usize) -> Result<Value> {
    Ok(match val {
        Value::String(s) => Value::String(render_callback_str(s, request_body, call_index)?),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|v| render_callback_json(v, request_body, call_index))
                .collect::<Result<_>>()?,
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| {
                    Ok((
                        render_callback_str(k, request_body, call_index)?,
                        render_callback_json(v, request_body, call_index)?,
                    ))
                })
                .collect::<Result<_>>()?,
        ),
        other => other.clone(),
    })
}

fn deliver_rendered_callback(
    inner: &ChaosServerInner,
    cb: &RenderedCallback,
) -> CallbackDeliveryRecord {
    let method_str = http_method_str(cb.method).to_string();
    let base_url = {
        let guard = inner.service_urls.read().unwrap_or_else(|e| e.into_inner());
        guard.get(&cb.service).cloned()
    };
    let Some(base_url) = base_url else {
        return CallbackDeliveryRecord {
            service: cb.service.clone(),
            method: method_str,
            path: cb.path.clone(),
            status: None,
            error: Some(format!(
                "callback target service '{}' is not active in run target",
                cb.service
            )),
            body: Value::Null,
        };
    };

    if !inner.allow_non_loopback_services && !env_guard::is_loopback_url(&base_url) {
        return CallbackDeliveryRecord {
            service: cb.service.clone(),
            method: method_str,
            path: cb.path.clone(),
            status: None,
            error: Some(format!(
                "callback target service '{}' URL '{}' is outside loopback",
                cb.service, base_url
            )),
            body: Value::Null,
        };
    }

    let url = format!("{}{}", base_url.trim_end_matches('/'), cb.path);
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(10))
        .redirects(0)
        .build();
    let mut req = agent.request(&method_str, &url);
    for (k, v) in &cb.headers {
        req = req.set(k, v);
    }
    if let Some(ct) = &cb.content_type {
        req = req.set("content-type", ct);
    }

    let response = match &cb.body_bytes {
        Some(bytes) => req.send_bytes(bytes),
        None => req.call(),
    };

    match response {
        Ok(resp) | Err(ureq::Error::Status(_, resp)) => {
            let status = resp.status();
            let mut bytes = Vec::new();
            let _ = resp
                .into_reader()
                .take(MAX_CALLBACK_RESPONSE_BYTES)
                .read_to_end(&mut bytes);
            let body = if bytes.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice::<Value>(&bytes)
                    .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
            };
            CallbackDeliveryRecord {
                service: cb.service.clone(),
                method: method_str,
                path: cb.path.clone(),
                status: Some(status),
                error: None,
                body,
            }
        }
        Err(e) => CallbackDeliveryRecord {
            service: cb.service.clone(),
            method: method_str,
            path: cb.path.clone(),
            status: None,
            error: Some(format!("callback delivery to {url} failed: {e}")),
            body: Value::Null,
        },
    }
}

fn summarize_deliveries(
    deliveries: Vec<CallbackDeliveryRecord>,
    buffered: usize,
) -> DeliverySummary {
    let failed = deliveries.iter().filter(|d| d.error.is_some()).count();
    let delivered = deliveries.len().saturating_sub(failed);
    DeliverySummary {
        delivered,
        failed,
        buffered,
        deliveries,
    }
}

fn apply_reorder<T>(mut items: Vec<T>, order: Option<&[usize]>) -> Vec<T> {
    if let Some(ord) = order
        && ord.len() == items.len()
    {
        let mut slots: Vec<Option<T>> = items.into_iter().map(Some).collect();
        let mut out = Vec::with_capacity(ord.len());
        for &idx in ord {
            if let Some(item) = slots.get_mut(idx).and_then(Option::take) {
                out.push(item);
            }
        }
        return out;
    }
    items.reverse();
    items
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

// -----------------------------------------------------------------------------
// Unit tests
// -----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::is_port_busy;

    struct EchoCallbackServer {
        port: u16,
        received: Arc<Mutex<Vec<Value>>>,
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl EchoCallbackServer {
        fn start() -> Self {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            let received = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let r_clone = Arc::clone(&received);
            let s_clone = Arc::clone(&stop);

            let handle = std::thread::spawn(move || {
                while !s_clone.load(Ordering::SeqCst) {
                    if let Ok((stream, _)) = listener.accept() {
                        if s_clone.load(Ordering::SeqCst) {
                            break;
                        }
                        let mut write_s = stream.try_clone().unwrap();
                        let mut reader = BufReader::new(stream);
                        if let Some(req) = read_http_request(&mut reader) {
                            r_clone.lock().unwrap().push(json!({
                                "method": req.method,
                                "path": req.path,
                                "headers": req.headers,
                                "body": req.body,
                            }));
                            let _ = write_http_response(
                                &mut write_s,
                                200,
                                &[("Content-Type".into(), "application/json".into())],
                                br#"{"received":true}"#,
                            );
                        }
                    }
                }
            });
            Self {
                port,
                received,
                stop,
                handle: Some(handle),
            }
        }
    }

    impl Drop for EchoCallbackServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port));
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    #[test]
    fn normal_route_and_drop_cleanup_leave_zero_open_ports() {
        let cfg = ChaosProviderConfig {
            name: "pix-gw".into(),
            env_var: Some("PIX_GATEWAY_URL".into()),
            port: None,
            routes: vec![ChaosRoute {
                method: Some(HttpMethod::Post),
                path: "/v1/transfers/*".into(),
                status: 201,
                headers: BTreeMap::from([("x-gw".into(), "chaos".into())]),
                body: Some(json!({ "ok": true, "provider": "pix-gw" })),
                body_text: None,
            }],
        };

        let running = start_chaos_providers(&[cfg], &EnvGuardConfig::default(), Ok, None).unwrap();
        let handles = running.handles();
        let gw = &handles["pix-gw"];
        let port = gw.port();
        assert!(port > 0);
        assert_eq!(
            running
                .env_vars()
                .get("PIX_GATEWAY_URL")
                .map(String::as_str),
            Some(gw.url())
        );

        let resp = ureq::post(&format!("{}/v1/transfers/tx-1", gw.url()))
            .set("authorization", "Bearer secret-jwt-token")
            .send_json(json!({ "amount": 500, "txId": "tx-1" }))
            .unwrap();
        assert_eq!(resp.status(), 201);
        assert_eq!(resp.header("x-gw"), Some("chaos"));
        let json_body: Value = resp.into_json().unwrap();
        assert_eq!(json_body["ok"], true);

        let inspected = gw.inspect_redacted(&[]);
        assert_eq!(inspected["count"], 1);
        assert_eq!(inspected["calls"][0]["index"], 1);
        assert_eq!(inspected["calls"][0]["accepted"], true);
        assert_eq!(inspected["calls"][0]["responded_status"], 201);
        assert_eq!(inspected["calls"][0]["body"]["txId"], "tx-1");
        assert_eq!(
            inspected["calls"][0]["headers"]["authorization"],
            "<redacted>"
        );

        drop(running);
        assert!(!is_port_busy(port), "chaos port stayed bound after drop");
    }

    #[test]
    fn status_fault_respects_skip_calls_and_for_calls() {
        let cfg = ChaosProviderConfig {
            name: "rate-gw".into(),
            env_var: None,
            port: None,
            routes: vec![ChaosRoute {
                method: None,
                path: "/pay".into(),
                status: 200,
                headers: BTreeMap::new(),
                body: Some(json!({ "ok": true })),
                body_text: None,
            }],
        };
        let running = start_chaos_providers(&[cfg], &EnvGuardConfig::default(), Ok, None).unwrap();
        let gw = &running.handles()["rate-gw"];
        gw.set_fault(
            ChaosFault::Status {
                status: 429,
                body: Some(json!({ "error": "rate_limit" })),
                body_text: None,
                headers: BTreeMap::from([("retry-after".into(), "1".into())]),
            },
            Some("/pay".into()),
            1,
            Some(1),
        )
        .unwrap();

        let call_status = |url: &str| match ureq::post(url).call() {
            Ok(r) | Err(ureq::Error::Status(_, r)) => r.status(),
            Err(e) => panic!("unexpected transport error: {e}"),
        };

        let url = format!("{}/pay", gw.url());
        assert_eq!(call_status(&url), 200); // skipped
        assert_eq!(call_status(&url), 429); // fault applied (for_calls: 1)
        assert_eq!(call_status(&url), 200); // automatically restored to normal
    }

    #[test]
    fn timeout_after_accept_fires_callback_and_closes_without_response() {
        let cb_srv = EchoCallbackServer::start();

        let cfg = ChaosProviderConfig {
            name: "ambig-gw".into(),
            env_var: None,
            port: None,
            routes: vec![ChaosRoute {
                method: Some(HttpMethod::Post),
                path: "/payout".into(),
                status: 200,
                headers: BTreeMap::new(),
                body: Some(json!({ "ok": true })),
                body_text: None,
            }],
        };
        let running = start_chaos_providers(&[cfg], &EnvGuardConfig::default(), Ok, None).unwrap();
        running.set_service_urls(&BTreeMap::from([(
            "app".into(),
            format!("http://127.0.0.1:{}", cb_srv.port),
        )]));
        let gw = &running.handles()["ambig-gw"];
        gw.set_fault(
            ChaosFault::TimeoutAfterAccept {
                hold_ms: 80,
                callback: Some(ChaosCallback {
                    service: "app".into(),
                    method: HttpMethod::Post,
                    path: "/webhooks/{{request.body.txId}}".into(),
                    headers: BTreeMap::from([("x-call".into(), "{{call_index}}".into())]),
                    body: Some(json!({
                        "txId": "{{request.body.txId}}",
                        "status": "CONFIRMED",
                        "seq": "{{call_index}}",
                    })),
                    body_text: None,
                }),
            },
            None,
            0,
            None,
        )
        .unwrap();

        let err = ureq::post(&format!("{}/payout", gw.url()))
            .send_json(json!({ "txId": "tx-ambig-42" }))
            .unwrap_err();
        assert!(
            matches!(err, ureq::Error::Transport(_)),
            "expected transport close error, got {err:?}"
        );

        let calls = gw.calls();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].accepted);
        assert_eq!(calls[0].fault_applied, "timeout_after_accept");
        assert_eq!(calls[0].responded_status, None);

        let cbs = cb_srv.received.lock().unwrap();
        assert_eq!(cbs.len(), 1);
        assert_eq!(cbs[0]["path"], "/webhooks/tx-ambig-42");
        assert_eq!(cbs[0]["body"]["txId"], "tx-ambig-42");
        assert_eq!(cbs[0]["body"]["seq"], "1");
        assert_eq!(cbs[0]["headers"]["x-call"], "1");
    }

    #[test]
    fn drop_closes_immediately_with_accepted_false() {
        let cfg = ChaosProviderConfig {
            name: "drop-gw".into(),
            env_var: None,
            port: None,
            routes: vec![],
        };
        let running = start_chaos_providers(&[cfg], &EnvGuardConfig::default(), Ok, None).unwrap();
        let gw = &running.handles()["drop-gw"];
        gw.set_fault(ChaosFault::Drop, None, 0, None).unwrap();

        let err = ureq::get(&format!("{}/any", gw.url())).call().unwrap_err();
        assert!(matches!(err, ureq::Error::Transport(_)));
        let calls = gw.calls();
        assert_eq!(calls.len(), 1);
        assert!(!calls[0].accepted);
        assert_eq!(calls[0].fault_applied, "drop");
        assert_eq!(calls[0].responded_status, None);
    }

    #[test]
    fn duplicate_and_reorder_deliver_expected_sequences() {
        let cb_srv = EchoCallbackServer::start();

        let cfg = ChaosProviderConfig {
            name: "hook-gw".into(),
            env_var: None,
            port: None,
            routes: vec![],
        };
        let running = start_chaos_providers(&[cfg], &EnvGuardConfig::default(), Ok, None).unwrap();
        running.set_service_urls(&BTreeMap::from([(
            "app".into(),
            format!("http://127.0.0.1:{}", cb_srv.port),
        )]));
        let gw = &running.handles()["hook-gw"];

        // Duplicate 2x via manual deliver
        let dup_cb = ChaosCallback {
            service: "app".into(),
            method: HttpMethod::Post,
            path: "/hook".into(),
            headers: BTreeMap::new(),
            body: Some(json!({ "kind": "dup", "id": "d1" })),
            body_text: None,
        };
        let sum = gw
            .deliver(&[dup_cb], Some(2), Some(5), false, None)
            .unwrap();
        assert_eq!(sum.delivered, 2);

        // Stateful Reorder buffer (buffer_size: 3, flush after 2) -> reverse order [2, 1]
        gw.set_fault(
            ChaosFault::Reorder {
                buffer_size: 3,
                order: None,
                callback: None,
            },
            None,
            0,
            None,
        )
        .unwrap();
        let cb1 = ChaosCallback {
            service: "app".into(),
            method: HttpMethod::Post,
            path: "/hook".into(),
            headers: BTreeMap::new(),
            body: Some(json!({ "seq": 1 })),
            body_text: None,
        };
        let cb2 = ChaosCallback {
            service: "app".into(),
            method: HttpMethod::Post,
            path: "/hook".into(),
            headers: BTreeMap::new(),
            body: Some(json!({ "seq": 2 })),
            body_text: None,
        };
        let s1 = gw.deliver(&[cb1], None, None, false, None).unwrap();
        assert_eq!(s1.delivered, 0);
        assert_eq!(s1.buffered, 1);
        let s2 = gw.deliver(&[cb2], None, None, false, None).unwrap();
        assert_eq!(s2.delivered, 0);
        assert_eq!(s2.buffered, 2);
        let flushed = gw.flush().unwrap();
        assert_eq!(flushed.delivered, 2);
        assert_eq!(flushed.buffered, 0);

        let events = cb_srv.received.lock().unwrap();
        assert_eq!(events.len(), 4);
        assert_eq!(events[0]["body"]["kind"], "dup");
        assert_eq!(events[1]["body"]["kind"], "dup");
        assert_eq!(events[2]["body"]["seq"], 2);
        assert_eq!(events[3]["body"]["seq"], 1);
    }

    #[test]
    fn validation_rejects_invalid_faults_and_routes() {
        assert!(
            validate_chaos_fault(&ChaosFault::Delay {
                delay_ms: 0,
                inner: None
            })
            .is_err()
        );
        assert!(
            validate_chaos_fault(&ChaosFault::Delay {
                delay_ms: 30_001,
                inner: None
            })
            .is_err()
        );
        assert!(
            validate_chaos_fault(&ChaosFault::Duplicate {
                times: 1,
                delay_between_ms: None,
                callback: ChaosCallback {
                    service: "app".into(),
                    method: HttpMethod::Post,
                    path: "/w".into(),
                    headers: BTreeMap::new(),
                    body: None,
                    body_text: None,
                },
            })
            .is_err()
        );
        assert!(
            validate_chaos_fault(&ChaosFault::Reorder {
                buffer_size: 2,
                order: Some(vec![0, 0]),
                callback: None,
            })
            .is_err()
        );
        assert!(validate_route_pattern("/v1/*/foo").is_err());
        assert!(validate_route_pattern("no-leading-slash").is_err());
        assert!(validate_route_pattern("/v1/payments/*").is_ok());
    }

    #[test]
    fn drop_interrupts_long_delay_immediately_without_hanging() {
        let cfg = ChaosProviderConfig {
            name: "slow-gw".into(),
            env_var: None,
            port: None,
            routes: vec![ChaosRoute {
                method: None,
                path: "/slow".into(),
                status: 200,
                headers: BTreeMap::new(),
                body: Some(json!({ "ok": true })),
                body_text: None,
            }],
        };
        let running = start_chaos_providers(&[cfg], &EnvGuardConfig::default(), Ok, None).unwrap();
        let gw = running.handles()["slow-gw"].clone();
        gw.set_fault(
            ChaosFault::Delay {
                delay_ms: 15_000,
                inner: None,
            },
            None,
            0,
            None,
        )
        .unwrap();

        let url = format!("{}/slow", gw.url());
        let client_thread = std::thread::spawn(move || {
            let _ = ureq::get(&url).call();
        });
        // Wait briefly so the request enters the interruptible sleep on the server thread.
        std::thread::sleep(Duration::from_millis(50));

        let drop_start = Instant::now();
        drop(running);
        let drop_elapsed = drop_start.elapsed();
        let _ = client_thread.join();

        assert!(
            drop_elapsed < Duration::from_secs(2),
            "Drop waited for full Delay instead of interrupting cleanly: {drop_elapsed:?}"
        );
    }

    #[test]
    fn replacing_reorder_fault_with_normal_clears_reorder_buffering() {
        let cb_srv = EchoCallbackServer::start();
        let cfg = ChaosProviderConfig {
            name: "clear-reorder".into(),
            env_var: None,
            port: None,
            routes: vec![],
        };
        let running = start_chaos_providers(&[cfg], &EnvGuardConfig::default(), Ok, None).unwrap();
        running.set_service_urls(&BTreeMap::from([(
            "app".into(),
            format!("http://127.0.0.1:{}", cb_srv.port),
        )]));
        let gw = &running.handles()["clear-reorder"];

        gw.set_fault(
            ChaosFault::Reorder {
                buffer_size: 3,
                order: None,
                callback: None,
            },
            None,
            0,
            None,
        )
        .unwrap();
        gw.set_fault(ChaosFault::Normal, None, 0, None).unwrap();

        let cb = ChaosCallback {
            service: "app".into(),
            method: HttpMethod::Post,
            path: "/hook".into(),
            headers: BTreeMap::new(),
            body: Some(json!({ "direct": true })),
            body_text: None,
        };
        let summary = gw.deliver(&[cb], None, None, false, None).unwrap();
        assert_eq!(summary.delivered, 1);
        assert_eq!(summary.failed, 0);
        assert_eq!(summary.buffered, 0);
    }
}
