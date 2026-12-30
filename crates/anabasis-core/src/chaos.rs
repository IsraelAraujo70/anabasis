//! What a `providers:` entry of the configuration says of the chaos provider: its routes, faults
//! and callbacks, and what is refused in them. `anabasis::chaos` serves them.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::EnvGuardConfig;
use crate::env_guard::{self, EnvOrigin};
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

static CHAOS_NAME_RE: std::sync::LazyLock<Regex> =
    std::sync::LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9-]{0,63}$").unwrap());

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

/// Result returned by `ChaosProviderHandle::deliver` and `ChaosProviderHandle::flush`, the handle
/// of the running proxy that `anabasis-env` owns.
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
