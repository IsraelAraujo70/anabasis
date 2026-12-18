//! Level 1 & Level 2 instance lifecycle manager (`anabasis run --sha`, `anabasis down`,
//! and reusable clean-run orchestration for `pair`, `mutant`, and `suite`).
//!
//! Responsibilities:
//! - Concurrent slot allocation (`0..slots`) with cross-platform exclusive file locks
//!   (`std::fs::File::try_lock` / `lock`) under `<workdir>/slots/slot-<n>.lock`.
//! - Deterministic port shifting (`slot 0 -> 0`; `slot n >= 1 -> base + step * n`) and
//!   template rendering for `slots.env`, service/DB/Redis endpoints, and lifecycle hooks.
//! - Git worktree lifecycle (`<workdir>/worktrees/<sha7>`, auto-prune on missing `.git`,
//!   clean-worktree verification) plus reusable helpers for mutant worktrees and orphan
//!   mutant slot markers (`<workdir>/slots/slot-<n>.mutant`) with RAII `Drop` cleanup
//!   and automatic recovery on subsequent slot acquisition.
//! - Parameterized lifecycle hook execution (`prepare`, `build`, `template`, `up`, `down`,
//!   `reset`, `teardown`) with timeout enforcement, dead-proxy precedence, generated
//!   `{{env_file}}`, and redacted output capture.
//! - Optional Postgres template DB creation/cloning (`COMMENT ON DATABASE` SHA stamping,
//!   `allow_create` guard so mutant runs never recreate templates) with unprivileged SQL
//!   role provisioning (`NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS`)
//!   and Redis `FLUSHALL` on reset.
//! - Post-`up` service healthcheck + dead-proxy verification and `anabasis down` teardown.

use std::collections::BTreeMap;
use std::collections::hash_map::RandomState;
use std::fs::File;
use std::hash::{BuildHasher, Hasher};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::Digest;

use crate::aws::ResolvedAwsConfig;
use crate::chaos::{self, RunningChaosProviders};
use crate::config::{DatabaseConfig, HookSpec, MAX_SLOTS_LIMIT, ProjectConfig, ServiceConfig};
use crate::containers::{self, RunningContainers};
use crate::env_guard::{self, EnvOrigin};
use crate::provider::{self, RunningProviders};
use crate::redact;
use crate::redis::RedisEndpoint;
use crate::runner::{self, ResolvedService, RunResult, RunTarget};
use crate::spec::ReproductionSpec;

/// Default maximum characters kept from lifecycle hook output when reporting errors.
const HOOK_OUTPUT_CAP: usize = 4_000;

/// Wait interval when all matching slots are currently held by other processes.
const SLOT_WAIT_INTERVAL: Duration = Duration::from_secs(2);

/// Default TCP readiness timeout when a service has a port but no HTTP healthcheck.
const DEFAULT_PORT_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

static TEMPLATE_TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\{\{([^{}]+)\}\}").unwrap());

static PG_IDENT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]{0,62}$").unwrap());

static RANDOM_COUNTER: AtomicU64 = AtomicU64::new(1);

// -----------------------------------------------------------------------------
// SlotContext: deterministic ports & template rendering
// -----------------------------------------------------------------------------

/// Deterministic port, path, and template context for a single slot execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotContext {
    pub slot: u8,
    pub sha: String,
    pub run_id: String,
    pub random_uuid: String,
    pub workdir: PathBuf,
    pub worktree: PathBuf,
    pub offset: u16,
    pub service_ports: BTreeMap<String, u16>,
    pub service_urls: BTreeMap<String, String>,
    pub container_ports: BTreeMap<String, u16>,
    pub container_extra_ports: BTreeMap<String, BTreeMap<String, u16>>,
    pub database_port: Option<u16>,
    pub redis_port: Option<u16>,
    pub provider_port_base: u16,
    pub aux_ports: BTreeMap<String, u16>,
}

impl SlotContext {
    /// Builds a [`SlotContext`] for `slot` by applying `PortOffset` to all declared
    /// service, container, database, Redis, provider, and `slots.ports` base ports.
    pub fn new(
        config: &ProjectConfig,
        slot: u8,
        sha: impl Into<String>,
        workdir: PathBuf,
        worktree: PathBuf,
    ) -> Result<Self> {
        let sha = sha.into();
        let workdir = absolutize_path(&workdir)?;
        let worktree = absolutize_path(&worktree)?;
        let random_uuid = containers::random_uuid_v4();
        let run_id = containers::generate_run_id();
        let port_offset = config
            .slots
            .as_ref()
            .map(|s| s.port_offset)
            .unwrap_or_default();
        let offset = port_offset.offset(slot)?;

        let shift = |base: u16, label: &str| -> Result<u16> {
            base.checked_add(offset).ok_or_else(|| {
                anyhow!("slot {slot}: port {base} ({label}) + offset {offset} overflows u16")
            })
        };

        let mut service_ports = BTreeMap::new();
        let mut service_urls = BTreeMap::new();
        for (name, svc) in &config.services {
            if let Some(base) = svc.port {
                let shifted = shift(base, &format!("services.{name}"))?;
                service_ports.insert(name.clone(), shifted);
                service_urls.insert(name.clone(), format!("http://127.0.0.1:{shifted}"));
            } else if let Some(url) = &svc.url {
                service_urls.insert(name.clone(), url.trim_end_matches('/').to_string());
            }
        }

        let mut container_ports = BTreeMap::new();
        let mut container_extra_ports = BTreeMap::new();
        for (name, container) in &config.containers {
            if let Some(base) = container.port {
                let shifted = shift(base, &format!("containers.{name}"))?;
                container_ports.insert(name.clone(), shifted);
            }
            if !container.ports.is_empty() {
                let mut extras = BTreeMap::new();
                for (pname, pmap) in &container.ports {
                    let shifted = shift(pmap.port, &format!("containers.{name}.ports.{pname}"))?;
                    extras.insert(pname.clone(), shifted);
                }
                container_extra_ports.insert(name.clone(), extras);
            }
        }

        let database_port = match &config.database {
            Some(db) => db.port.map(|p| shift(p, "database.port")).transpose()?,
            None => None,
        };

        let redis_port = match &config.redis {
            Some(r) => r.port.map(|p| shift(p, "redis.port")).transpose()?,
            None => None,
        };

        let provider_port_base = shift(config.providers.port_base, "providers.port_base")?;

        let mut aux_ports = BTreeMap::new();
        if let Some(slots_cfg) = &config.slots {
            for (name, &base) in &slots_cfg.ports {
                let shifted = shift(base, &format!("slots.ports.{name}"))?;
                aux_ports.insert(name.clone(), shifted);
            }
        }

        let mut ctx = Self {
            slot,
            sha,
            run_id,
            random_uuid,
            workdir,
            worktree,
            offset,
            service_ports,
            service_urls,
            container_ports,
            container_extra_ports,
            database_port,
            redis_port,
            provider_port_base,
            aux_ports,
        };

        // Re-render any templated `service.url` values (when `port` was not set).
        let empty = BTreeMap::new();
        for (name, svc) in &config.services {
            if svc.port.is_none()
                && let Some(raw_url) = &svc.url
                && raw_url.contains("{{")
            {
                let rendered = ctx.render_template(raw_url, "", &empty)?;
                ctx.service_urls
                    .insert(name.clone(), rendered.trim_end_matches('/').to_string());
            }
        }

        Ok(ctx)
    }

    /// Returns a clone of this [`SlotContext`] with a fresh `run_id` and `random_uuid`
    /// while preserving the slot number, SHA, workdir, worktree, and shifted ports.
    pub fn fresh_run(&self) -> Self {
        let mut next = self.clone();
        next.random_uuid = containers::random_uuid_v4();
        next.run_id = containers::generate_run_id();
        next
    }

    /// Returns the loopback port for the `index`-th fake provider in this slot.
    pub fn provider_port(&self, index: usize) -> Result<u16> {
        let delta =
            u16::try_from(index).map_err(|_| anyhow!("provider index {index} overflows u16"))?;
        self.provider_port_base.checked_add(delta).ok_or_else(|| {
            anyhow!(
                "slot {}: provider port {} + {index} overflows u16",
                self.slot,
                self.provider_port_base
            )
        })
    }

    /// Returns the resolved base URL for a declared service.
    pub fn service_url(&self, name: &str) -> Result<String> {
        self.service_urls
            .get(name)
            .cloned()
            .ok_or_else(|| anyhow!("service '{name}' has neither url nor port configured"))
    }

    /// Renders `{{...}}` placeholders in `template`.
    ///
    /// Supported tokens:
    /// - `{{slot}}`, `{{sha}}`, `{{sha7}}`, `{{workdir}}`, `{{worktree}}`
    /// - `{{ports.<name>}}`, `{{services.<name>.port}}`
    /// - `{{database.port}}`, `{{redis.port}}`, `{{random_hex_32}}`
    /// - Any extra key supplied in `extra` (such as `services` or `env_file`).
    ///
    /// Tokens starting with `.` (e.g. Go templates such as `{{.State.Health}}`) are
    /// preserved verbatim so Docker/CLI format flags inside lifecycle hooks work.
    pub fn render_template(
        &self,
        template: &str,
        random_hex: &str,
        extra: &BTreeMap<String, String>,
    ) -> Result<String> {
        if !template.contains("{{") {
            return Ok(template.to_string());
        }

        let mut error: Option<anyhow::Error> = None;
        let rendered = TEMPLATE_TOKEN_RE.replace_all(template, |caps: &regex::Captures<'_>| {
            if error.is_some() {
                return String::new();
            }
            let raw_key = caps[1].trim();
            if raw_key.starts_with('.') {
                return caps[0].to_string();
            }
            if let Some(val) = extra.get(raw_key) {
                return val.clone();
            }
            match self.resolve_token(raw_key, random_hex) {
                Ok(val) => val,
                Err(e) => {
                    error = Some(e);
                    String::new()
                }
            }
        });

        if let Some(e) = error {
            return Err(e);
        }
        Ok(rendered.into_owned())
    }

    fn resolve_token(&self, key: &str, random_hex: &str) -> Result<String> {
        match key {
            "slot" => Ok(self.slot.to_string()),
            "sha" => Ok(self.sha.clone()),
            "sha7" => Ok(short_sha(&self.sha).to_string()),
            "run_id" => Ok(self.run_id.clone()),
            "random_uuid" => Ok(self.random_uuid.clone()),
            "workdir" => Ok(self.workdir.display().to_string()),
            "worktree" => Ok(self.worktree.display().to_string()),
            "database.port" => self
                .database_port
                .map(|p| p.to_string())
                .ok_or_else(|| anyhow!("template '{{{{database.port}}}}' requires database.port")),
            "redis.port" => self
                .redis_port
                .map(|p| p.to_string())
                .ok_or_else(|| anyhow!("template '{{{{redis.port}}}}' requires redis.port")),
            "random_hex_32" => {
                if random_hex.is_empty() {
                    Ok(random_hex_32())
                } else {
                    Ok(random_hex.to_string())
                }
            }
            _ => {
                if let Some(port_name) = key.strip_prefix("ports.") {
                    return self
                        .aux_ports
                        .get(port_name)
                        .map(|p| p.to_string())
                        .ok_or_else(|| {
                            anyhow!(
                                "template '{{{{ports.{port_name}}}}}': unknown port in slots.ports"
                            )
                        });
                }
                if let Some(rest) = key.strip_prefix("services.")
                    && let Some(svc_name) = rest.strip_suffix(".port")
                {
                    return self
                        .service_ports
                        .get(svc_name)
                        .map(|p| p.to_string())
                        .ok_or_else(|| {
                            anyhow!(
                                "template '{{{{services.{svc_name}.port}}}}': service '{svc_name}' has no port configured"
                            )
                        });
                }
                if let Some(rest) = key.strip_prefix("containers.") {
                    if let Some(name) = rest.strip_suffix(".port") {
                        return self
                            .container_ports
                            .get(name)
                            .map(|p| p.to_string())
                            .ok_or_else(|| {
                                anyhow!(
                                    "template '{{{{containers.{name}.port}}}}': container '{name}' has no primary port configured"
                                )
                            });
                    }
                    if let Some(name) = rest.strip_suffix(".url") {
                        return self
                            .container_ports
                            .get(name)
                            .map(|p| format!("http://127.0.0.1:{p}"))
                            .ok_or_else(|| {
                                anyhow!(
                                    "template '{{{{containers.{name}.url}}}}': container '{name}' has no primary port configured"
                                )
                            });
                    }
                    if let Some((name, pname)) = rest.split_once(".ports.") {
                        return self
                            .container_extra_ports
                            .get(name)
                            .and_then(|m| m.get(pname))
                            .map(|p| p.to_string())
                            .ok_or_else(|| {
                                anyhow!(
                                    "template '{{{{containers.{name}.ports.{pname}}}}}': unknown container port"
                                )
                            });
                    }
                }
                bail!("unknown template placeholder '{{{{{key}}}}}'")
            }
        }
    }

    /// Exports all slot/container/run template tokens as a flat lookup table for step
    /// runtime interpolation (`{{slot}}`, `{{run_id}}`, `{{random_uuid}}`,
    /// `{{containers.<name>.port}}`, `{{containers.<name>.url}}`, etc.).
    pub fn runtime_templates(&self, aws: Option<&ResolvedAwsConfig>) -> BTreeMap<String, String> {
        let mut map = BTreeMap::new();
        map.insert("slot".to_string(), self.slot.to_string());
        map.insert("run_id".to_string(), self.run_id.clone());
        map.insert("random_uuid".to_string(), self.random_uuid.clone());
        map.insert("workdir".to_string(), self.workdir.display().to_string());
        map.insert("worktree".to_string(), self.worktree.display().to_string());
        if !self.sha.is_empty() {
            map.insert("sha".to_string(), self.sha.clone());
            map.insert("sha7".to_string(), short_sha(&self.sha).to_string());
        }
        for (name, port) in &self.service_ports {
            map.insert(format!("services.{name}.port"), port.to_string());
        }
        for (name, url) in &self.service_urls {
            map.insert(format!("services.{name}.url"), url.clone());
        }
        for (name, port) in &self.container_ports {
            map.insert(format!("containers.{name}.port"), port.to_string());
            map.insert(
                format!("containers.{name}.url"),
                format!("http://127.0.0.1:{port}"),
            );
        }
        for (name, extras) in &self.container_extra_ports {
            for (pname, port) in extras {
                map.insert(format!("containers.{name}.ports.{pname}"), port.to_string());
            }
        }
        if let Some(p) = self.database_port {
            map.insert("database.port".to_string(), p.to_string());
        }
        if let Some(p) = self.redis_port {
            map.insert("redis.port".to_string(), p.to_string());
        }
        for (name, port) in &self.aux_ports {
            map.insert(format!("ports.{name}"), port.to_string());
        }
        if let Some(aws_cfg) = aws {
            map.insert("aws.endpoint".to_string(), aws_cfg.endpoint.clone());
            map.insert("aws.region".to_string(), aws_cfg.region.clone());
            if let Some(prefix) = &aws_cfg.table_prefix {
                map.insert("aws.table_prefix".to_string(), prefix.clone());
            }
        }
        map
    }

    /// Renders `config.slots.env` for this slot. A single `{{random_hex_32}}` value is
    /// shared across all entries rendered in one call so sibling services share keys.
    pub fn render_slot_env(&self, config: &ProjectConfig) -> Result<BTreeMap<String, String>> {
        let Some(slots_cfg) = &config.slots else {
            return Ok(BTreeMap::new());
        };
        let random_hex = random_hex_32();
        let empty = BTreeMap::new();
        let mut out = BTreeMap::new();
        for (k, v) in &slots_cfg.env {
            let rendered = self
                .render_template(v, &random_hex, &empty)
                .with_context(|| format!("slots.env.{k}"))?;
            out.insert(k.clone(), rendered);
        }
        Ok(out)
    }

    /// Resolves the reproduction SQL connection URL/DSN for this slot (using the
    /// configured unprivileged role when present).
    pub fn database_url(&self, config: &ProjectConfig) -> Result<Option<String>> {
        let Some(db) = &config.database else {
            return Ok(None);
        };
        let empty = BTreeMap::new();
        if let Some(url) = &db.url {
            let rendered = self.render_template(url, "", &empty)?;
            env_guard::validate_dsn_url(&rendered, &config.env_guard)?;
            return Ok(Some(rendered));
        }
        let port = self
            .database_port
            .ok_or_else(|| anyhow!("database requires url or port"))?;
        let dbname = db
            .database
            .as_deref()
            .ok_or_else(|| anyhow!("database requires url or database name"))?;
        let mut dsn = format!(
            "host={} port={port} dbname={dbname} connect_timeout=5",
            db.host
        );
        if let Some(role) = &db.role {
            dsn.push_str(&format!(
                " user={} password={}",
                quote_libpq_value(&role.name),
                quote_libpq_value(&role.password)
            ));
        }
        Ok(Some(dsn))
    }

    /// Resolves the admin Postgres connection URL/DSN for template & database DDL.
    pub fn database_admin_url(&self, config: &ProjectConfig) -> Result<Option<String>> {
        let Some(db) = &config.database else {
            return Ok(None);
        };
        let empty = BTreeMap::new();
        if let Some(admin_url) = &db.admin_url {
            let rendered = self.render_template(admin_url, "", &empty)?;
            return Ok(Some(rendered));
        }
        let Some(port) = self.database_port else {
            return Ok(None);
        };
        Ok(Some(format!(
            "host={} port={port} user=postgres password=postgres dbname=postgres connect_timeout=5",
            db.host
        )))
    }

    /// Resolves an admin connection targeting a specific `dbname` (e.g. to apply
    /// schema/table grants to the migrated database before snapshotting a template).
    pub fn database_admin_url_for_db(
        &self,
        config: &ProjectConfig,
        dbname: &str,
    ) -> Result<Option<String>> {
        let Some(base) = self.database_admin_url(config)? else {
            return Ok(None);
        };
        Ok(Some(override_pg_dbname(&base, dbname)))
    }

    /// Resolves the loopback [`RedisEndpoint`] for this slot.
    pub fn redis_endpoint(&self, config: &ProjectConfig) -> Result<Option<RedisEndpoint>> {
        let Some(redis) = &config.redis else {
            return Ok(None);
        };
        let empty = BTreeMap::new();
        if let Some(url) = &redis.url {
            let rendered = self.render_template(url, "", &empty)?;
            let mut effective = redis.clone();
            effective.url = Some(rendered);
            return runner::resolve_redis_endpoint(&effective).map(Some);
        }
        let port = self
            .redis_port
            .ok_or_else(|| anyhow!("redis requires url or port"))?;
        RedisEndpoint::new(&redis.host, port, redis.password.clone()).map(Some)
    }

    /// Resolves a templated relative/absolute path under `self.worktree`.
    pub fn resolve_worktree_path(&self, raw: &str) -> Result<PathBuf> {
        let empty = BTreeMap::new();
        let rendered = self.render_template(raw, "", &empty)?;
        Ok(resolve_under(&self.worktree, &rendered))
    }
}

// -----------------------------------------------------------------------------
// Postgres template status & DDL helpers
// -----------------------------------------------------------------------------

/// State of a slot's Postgres clean template database relative to the target SHA.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TemplateStatus {
    /// Template exists and its `COMMENT ON DATABASE` matches the exact target SHA.
    MatchesSha,
    /// Template does not exist (or Postgres is not reachable yet).
    Missing,
    /// Template exists with a different (or empty) SHA comment.
    DifferentSha(String),
}

impl TemplateStatus {
    /// Classifies a database comment (`shobj_description`) against `sha`.
    pub fn from_comment(comment: Option<&str>, sha: &str) -> Self {
        match comment {
            None => Self::Missing,
            Some(c) if !sha.is_empty() && c == sha => Self::MatchesSha,
            Some(c) => Self::DifferentSha(c.to_string()),
        }
    }
}

/// Validates a Postgres identifier before interpolating into DDL statements.
pub fn validate_pg_ident(ident: &str, label: &str) -> Result<()> {
    if !PG_IDENT_RE.is_match(ident) {
        bail!(
            "{label} '{ident}' is not a safe Postgres identifier (expected [A-Za-z_][A-Za-z0-9_]{{0,62}})"
        );
    }
    Ok(())
}

fn escape_pg_literal(s: &str) -> String {
    s.replace('\'', "''")
}

fn quote_libpq_value(s: &str) -> String {
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        s.to_string()
    } else {
        let escaped = s.replace('\\', "\\\\").replace('\'', "\\'");
        format!("'{escaped}'")
    }
}

fn override_pg_dbname(conn: &str, dbname: &str) -> String {
    if let Some((prefix, rest)) = conn.split_once("://") {
        let (before_query, query) = match rest.split_once('?') {
            Some((a, q)) => (a, Some(q)),
            None => (rest, None),
        };
        let authority = match before_query.split_once('/') {
            Some((auth, _)) => auth,
            None => before_query,
        };
        return match query {
            Some(q) => format!("{prefix}://{authority}/{dbname}?{q}"),
            None => format!("{prefix}://{authority}/{dbname}"),
        };
    }

    let mut replaced = false;
    let mut parts = Vec::new();
    for tok in conn.split_whitespace() {
        if tok.starts_with("dbname=") {
            parts.push(format!("dbname={dbname}"));
            replaced = true;
        } else {
            parts.push(tok.to_string());
        }
    }
    if !replaced {
        parts.push(format!("dbname={dbname}"));
    }
    parts.join(" ")
}

// -----------------------------------------------------------------------------
// Persisted slot state & orphan mutant tracking
// -----------------------------------------------------------------------------

/// Persisted metadata for an allocated slot at `<workdir>/slots/slot-<n>.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SlotInstance {
    pub slot: u8,
    pub sha: String,
    pub worktree: PathBuf,
    pub updated_at_ms: u128,
}

/// Result of non-blocking slot selection: locked reservations plus evicted old instances.
type SlotSelection = (Vec<Arc<SlotReservation>>, Vec<SlotInstance>);

/// Active slot reservation holding an exclusive OS file lock on `slot-<n>.lock`.
/// Dropping the reservation automatically releases the OS lock (including on crash).
#[derive(Debug)]
pub struct SlotReservation {
    pub instance: SlotInstance,
    pub context: SlotContext,
    _lock: File,
}

/// Marker stored at `<workdir>/slots/slot-<n>.mutant` while a mutant worktree may
/// have running services or fake providers on slot `n`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct MutantRecord {
    worktree: PathBuf,
    lock_name: String,
    sha: String,
}

/// RAII guard for a mutant registered on a clean slot.
///
/// On normal completion ([`MutantSlotGuard::finish`]) or early error (`Drop`),
/// stops the mutant's fake providers and services and removes the slot marker.
/// If the process dies without running `Drop` (e.g. `SIGKILL`), the marker remains
/// so the next process acquiring that slot automatically cleans up the remnants
/// (Lesson U1).
#[derive(Debug)]
pub struct MutantSlotGuard {
    workbench: Workbench,
    slot: u8,
    record: MutantRecord,
    marker_path: PathBuf,
    finished: bool,
}

impl MutantSlotGuard {
    /// Tears down mutant services/providers and removes the slot marker, returning
    /// any error to the caller.
    pub fn finish(mut self) -> Result<()> {
        self.finished = true;
        self.workbench
            .teardown_mutant_record(self.slot, &self.record, &self.marker_path)
    }
}

impl Drop for MutantSlotGuard {
    fn drop(&mut self) {
        if !self.finished
            && let Err(e) =
                self.workbench
                    .teardown_mutant_record(self.slot, &self.record, &self.marker_path)
        {
            eprintln!(
                "anabasis: failed to tear down mutant {} on slot {} ({e:#}); next slot reservation will retry",
                self.record.worktree.display(),
                self.slot
            );
        }
    }
}

// -----------------------------------------------------------------------------
// Clean-run options & Workbench
// -----------------------------------------------------------------------------

/// Options passed to [`Workbench::run_once`] by `run`, `pair`, `mutant`, and `suite`.
#[derive(Debug, Clone)]
pub struct RunOnceOptions<'a> {
    /// Git commit/ref to test (Level 2). `None` runs Level 1 (or `HEAD` when a Level 2
    /// repo is configured without an explicit `--sha`).
    pub sha: Option<&'a str>,
    /// Pre-reserved slot to reuse (used by `pair`, `mutant`, `suite`).
    pub reservation: Option<&'a SlotReservation>,
    /// Optional suite-scoped running containers to reuse across specs on the same worker/slot.
    pub reused_containers: Option<&'a RunningContainers>,
    /// Optional worktree override (used by `mutant` to run inside a mutant worktree on
    /// an already-reserved clean slot).
    pub worktree_override: Option<&'a Path>,
    /// Whether `ensure_template` is permitted to create/rebuild the Postgres template DB.
    /// Mutant runs MUST set this to `false` (Lesson U4).
    pub allow_template_create: bool,
    /// Optional output directory for run evidence (`steps.jsonl`, `formal.json`, etc.).
    pub out_dir: Option<&'a Path>,
    /// Directory containing the spec YAML (added to formal search roots).
    pub spec_dir: Option<&'a Path>,
    /// Skip formal TLA+ conformance checking (`--no-formal`).
    pub skip_formal: bool,
    /// Force running `lifecycle.build` before `lifecycle.up` (e.g. on mutant worktrees).
    pub run_build: bool,
    /// Generate `replay.json`, `replay.html`, and `replay.md` inside `evidence_dir` when finished.
    /// Standalone `anabasis run` leaves this `true`; `pair` and `mutant` set this `false`
    /// so they emit one combined replay at the parent evidence directory.
    pub generate_replay: bool,
}

impl Default for RunOnceOptions<'_> {
    fn default() -> Self {
        Self {
            sha: None,
            reservation: None,
            reused_containers: None,
            worktree_override: None,
            allow_template_create: true,
            out_dir: None,
            spec_dir: None,
            skip_formal: false,
            run_build: false,
            generate_replay: true,
        }
    }
}

/// Unified Level 1 & Level 2 lifecycle orchestrator.
#[derive(Debug, Clone)]
pub struct Workbench {
    pub config: ProjectConfig,
    pub config_dir: PathBuf,
    pub workdir: PathBuf,
    pub repo: Option<PathBuf>,
    pub slots: u8,
}

impl Workbench {
    /// Builds a [`Workbench`] from a validated [`ProjectConfig`] and optional CLI overrides.
    pub fn from_config(
        config: ProjectConfig,
        config_dir: PathBuf,
        workdir_override: Option<PathBuf>,
        repo_override: Option<PathBuf>,
        slots_override: Option<u8>,
    ) -> Result<Self> {
        let config_dir = absolutize_path(&config_dir)?;
        let workdir = match workdir_override {
            Some(w) => absolutize_path(&w)?,
            None => absolutize_path(&resolve_under(&config_dir, &config.workdir))?,
        };
        let repo = match repo_override {
            Some(r) => Some(absolutize_path(&r)?),
            None => config
                .repo
                .as_deref()
                .map(|r| absolutize_path(&resolve_under(&config_dir, r)))
                .transpose()?,
        };

        let max_slots = config
            .slots
            .as_ref()
            .map(|s| s.max)
            .unwrap_or(MAX_SLOTS_LIMIT);
        let default_slots = config.slots.as_ref().map(|s| s.default).unwrap_or(1);
        let slots = match slots_override {
            Some(0) => bail!("--slots must be at least 1"),
            Some(n) if n > max_slots => {
                bail!("--slots ({n}) exceeds configured slots.max ({max_slots})")
            }
            Some(n) if n > MAX_SLOTS_LIMIT => {
                bail!("--slots ({n}) exceeds hard limit ({MAX_SLOTS_LIMIT})")
            }
            Some(n) => n,
            None => default_slots,
        };

        Ok(Self {
            config,
            config_dir,
            workdir,
            repo,
            slots,
        })
    }

    /// Directory where evidence runs are stored by default.
    pub fn evidence_root(&self) -> PathBuf {
        self.workdir.join("evidence")
    }

    /// Directory storing slot locks, slot JSON state, env files, and orphan mutant markers.
    pub fn slots_dir(&self) -> Result<PathBuf> {
        let dir = self.workdir.join("slots");
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("failed to create slots dir {}", dir.display()))?;
        Ok(dir)
    }

    /// Directory storing clean git worktrees (`<workdir>/worktrees/<sha7>`).
    pub fn worktrees_dir(&self) -> PathBuf {
        self.workdir.join("worktrees")
    }

    /// Directory storing mutant git worktrees (`<workdir>/mutants/<sha7>-<hash>`).
    pub fn mutants_dir(&self) -> PathBuf {
        self.workdir.join("mutants")
    }

    fn slot_lock_path(&self, slot: u8) -> Result<PathBuf> {
        Ok(self.slots_dir()?.join(format!("slot-{slot}.lock")))
    }

    fn slot_state_path(&self, slot: u8) -> Result<PathBuf> {
        Ok(self.slots_dir()?.join(format!("slot-{slot}.json")))
    }

    fn slot_env_file_path(&self, slot: u8) -> Result<PathBuf> {
        Ok(self.slots_dir()?.join(format!("slot-{slot}.env")))
    }

    /// Path to the orphan mutant marker for `slot` (`<workdir>/slots/slot-<n>.mutant`).
    pub fn mutant_marker_path(&self, slot: u8) -> Result<PathBuf> {
        Ok(self.slots_dir()?.join(format!("slot-{slot}.mutant")))
    }

    /// Directory where fake provider PIDs are tracked for a slot or worktree.
    pub fn provider_pids_dir(&self, slot: u8, worktree: &Path) -> Result<PathBuf> {
        let is_mutant = worktree.starts_with(self.mutants_dir());
        if is_mutant {
            let name = worktree
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("mutant");
            Ok(self.slots_dir()?.join(format!("mutant-pids-{name}")))
        } else {
            Ok(self.slots_dir()?.join(format!("slot-{slot}-providers")))
        }
    }

    fn open_lock_file(&self, name: &str) -> Result<File> {
        let path = self.slots_dir()?.join(name);
        File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("failed to open lock file {}", path.display()))
    }

    fn acquire_general_lock(&self) -> Result<File> {
        let file = self.open_lock_file("general.lock")?;
        file.lock()
            .context("failed to acquire general slot coordinator lock")?;
        Ok(file)
    }

    // -------------------------------------------------------------------------
    // Git & Worktree management
    // -------------------------------------------------------------------------

    /// Resolves `sha_ref` to a full commit SHA inside `self.repo`, fetching from
    /// `origin` if needed.
    pub fn resolve_sha(&self, sha_ref: &str) -> Result<String> {
        let repo = self.repo.as_deref().ok_or_else(|| {
            anyhow!("git ref '{sha_ref}' requires Level 2 configuration with 'repo' (or --repo)")
        })?;
        let target = format!("{sha_ref}^{{commit}}");
        if let Ok(full) = git(repo, &["rev-parse", "--verify", "-q", &target]) {
            return Ok(full);
        }
        let _ = git(repo, &["fetch", "-q", "origin"]);
        if let Ok(full) = git(repo, &["rev-parse", "--verify", "-q", &target]) {
            return Ok(full);
        }
        let _ = git(repo, &["fetch", "-q", "origin", sha_ref]);
        git(repo, &["rev-parse", "--verify", "-q", &target])
            .with_context(|| format!("git commit '{sha_ref}' not found in {}", repo.display()))
    }

    /// Candidate clean worktree paths for `sha`:
    /// `<workdir>/worktrees/<sha7>`, `<workdir>/worktrees/<sha7>-2`, ...
    pub fn clean_worktree_candidates(&self, sha: &str) -> Vec<PathBuf> {
        let short = short_sha(sha);
        let base = self.worktrees_dir();
        (1..=usize::from(MAX_SLOTS_LIMIT))
            .map(|k| {
                if k == 1 {
                    base.join(short)
                } else {
                    base.join(format!("{short}-{k}"))
                }
            })
            .collect()
    }

    /// Creates or reuses a detached git worktree at `worktree` pinned to `sha`.
    ///
    /// If `worktree` exists without a `.git` file (remnant of an interrupted `worktree add`)
    /// or was manually deleted, removes the remnant, runs `git worktree prune`, and recreates
    /// the worktree cleanly.
    pub fn ensure_worktree(&self, sha: &str, worktree: &Path) -> Result<()> {
        let repo = self.repo.as_deref().ok_or_else(|| {
            anyhow!("creating a git worktree requires Level 2 configuration with 'repo'")
        })?;
        if !worktree.join(".git").exists() {
            if worktree.exists() {
                std::fs::remove_dir_all(worktree).with_context(|| {
                    format!("failed to clean incomplete worktree {}", worktree.display())
                })?;
            }
            if let Some(parent) = worktree.parent() {
                std::fs::create_dir_all(parent)?;
            }
            git(repo, &["worktree", "prune"])?;
            let wt_str = worktree.to_string_lossy();
            git(repo, &["worktree", "add", "--detach", &wt_str, sha])?;
        }
        let head = git(worktree, &["rev-parse", "HEAD"])?;
        if head != sha {
            bail!(
                "worktree {} is at commit {head}, expected {sha}",
                worktree.display()
            );
        }
        Ok(())
    }

    /// Prepares a clean worktree at `ctx.worktree`: creates/reuses the git worktree,
    /// verifies that it has no uncommitted or untracked non-ignored files, and runs
    /// `lifecycle.prepare` once per SHA.
    pub fn prepare_clean_worktree(&self, ctx: &SlotContext) -> Result<()> {
        self.ensure_worktree(&ctx.sha, &ctx.worktree)?;
        verify_clean_worktree(&ctx.worktree)?;

        let stamp = self.prepare_stamp_path(&ctx.worktree);
        if std::fs::read_to_string(&stamp).ok().as_deref() != Some(ctx.sha.as_str()) {
            if let Some(hook) = self
                .config
                .lifecycle
                .as_ref()
                .and_then(|l| l.prepare.as_ref())
            {
                self.run_hook(
                    "prepare",
                    hook,
                    ctx,
                    &BTreeMap::new(),
                    &BTreeMap::new(),
                    &BTreeMap::new(),
                    &[],
                )?;
            }
            if let Some(parent) = stamp.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&stamp, &ctx.sha)?;
        }
        Ok(())
    }

    fn prepare_stamp_path(&self, worktree: &Path) -> PathBuf {
        let name = worktree
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("worktree");
        self.worktrees_dir().join(format!(".prepared-{name}"))
    }

    fn build_stamp_path(&self, worktree: &Path) -> PathBuf {
        let name = worktree
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("worktree");
        self.worktrees_dir().join(format!(".built-{name}"))
    }

    // -------------------------------------------------------------------------
    // Mutant worktree & orphan slot marker helpers (reusable by Slice 5)
    // -------------------------------------------------------------------------

    /// Deterministic mutant worktree path (`<workdir>/mutants/mutant-<sha7>-<patch_hash>`).
    pub fn mutant_worktree_path(&self, sha: &str, patch_hash: &str) -> PathBuf {
        self.mutants_dir()
            .join(format!("mutant-{}-{patch_hash}", short_sha(sha)))
    }

    /// Lock file name for a mutant worktree inside `<workdir>/slots/`.
    pub fn mutant_lock_name(sha: &str, patch_hash: &str) -> String {
        format!("mutant-{}-{patch_hash}.lock", short_sha(sha))
    }

    /// Acquires the exclusive lock for a mutant worktree (`<workdir>/slots/mutant-<sha7>-<hash>.lock`).
    pub fn lock_mutant(&self, sha: &str, patch_hash: &str) -> Result<(File, String)> {
        let lock_name = Self::mutant_lock_name(sha, patch_hash);
        let file = self.open_lock_file(&lock_name)?;
        file.lock()
            .with_context(|| format!("failed to acquire mutant lock {lock_name}"))?;
        Ok((file, lock_name))
    }

    /// Creates or reuses a mutant worktree at `sha`, resets tracked/untracked state,
    /// applies the validated `patch_bytes`, and verifies that only `expected_files` changed.
    pub fn prepare_mutant_worktree(
        &self,
        sha: &str,
        patch_hash: &str,
        patch_bytes: &[u8],
        expected_files: &[String],
    ) -> Result<PathBuf> {
        let worktree = self.mutant_worktree_path(sha, patch_hash);
        {
            let _general = self.acquire_general_lock()?;
            std::fs::create_dir_all(self.mutants_dir())?;
            self.ensure_worktree(sha, &worktree)?;
        }

        git(&worktree, &["reset", "-q", "--hard", "HEAD"])?;
        git(&worktree, &["clean", "-fdq"])?;

        let applied = git_with_stdin(
            &worktree,
            &["apply", "--whitespace=nowarn", "-"],
            patch_bytes,
        )?;
        if !applied.status.success() {
            bail!(
                "mutant patch does not apply cleanly on {}: {}",
                short_sha(sha),
                String::from_utf8_lossy(&applied.stderr).trim()
            );
        }

        let mut changed: Vec<String> = [
            git(&worktree, &["diff", "--name-only", "HEAD"])?,
            git(&worktree, &["ls-files", "--others", "--exclude-standard"])?,
        ]
        .iter()
        .flat_map(|s| s.lines().filter(|l| !l.is_empty()).map(str::to_string))
        .collect();
        let mut declared = expected_files.to_vec();
        changed.sort();
        declared.sort();
        if changed != declared {
            bail!(
                "after applying mutant patch, changed files were {changed:?}, expected {declared:?}"
            );
        }

        Ok(worktree)
    }

    /// Records that a mutant worktree is running on `slot` before starting its services
    /// or fake providers. Returns an RAII [`MutantSlotGuard`] that tears down mutant
    /// services/providers and deletes the marker on completion or early error.
    pub fn register_mutant_on_slot(
        &self,
        slot: u8,
        worktree: &Path,
        sha: &str,
        lock_name: &str,
    ) -> Result<MutantSlotGuard> {
        validate_mutant_lock_name(lock_name)?;
        let marker_path = self.mutant_marker_path(slot)?;
        let record = MutantRecord {
            worktree: worktree.to_path_buf(),
            lock_name: lock_name.to_string(),
            sha: sha.to_string(),
        };
        let tmp_path = marker_path.with_extension("mutant.tmp");
        std::fs::write(&tmp_path, serde_json::to_string_pretty(&record)?)?;
        std::fs::rename(&tmp_path, &marker_path)?;
        Ok(MutantSlotGuard {
            workbench: self.clone(),
            slot,
            record,
            marker_path,
            finished: false,
        })
    }

    /// Cleans up orphan mutant markers belonging to `lock_name` across all slots.
    /// Caller must hold the mutant lock named `lock_name`.
    pub fn cleanup_mutant_leftovers(&self, lock_name: &str) -> Result<()> {
        validate_mutant_lock_name(lock_name)?;
        for slot in 0..MAX_SLOTS_LIMIT {
            let marker = self.mutant_marker_path(slot)?;
            if let Some(record) = read_mutant_marker(&marker)?
                && record.lock_name == lock_name
            {
                self.teardown_mutant_record(slot, &record, &marker)?;
            }
        }
        Ok(())
    }

    fn teardown_mutant_record(
        &self,
        slot: u8,
        record: &MutantRecord,
        marker_path: &Path,
    ) -> Result<()> {
        let pids_dir = self.provider_pids_dir(slot, &record.worktree)?;
        provider::cleanup_leftovers(&pids_dir)?;

        if record.worktree.exists()
            && let Some(down_hook) = self.config.lifecycle.as_ref().and_then(|l| l.down.as_ref())
        {
            let ctx = SlotContext::new(
                &self.config,
                slot,
                &record.sha,
                self.workdir.clone(),
                record.worktree.clone(),
            )?;
            self.run_hook(
                "down",
                down_hook,
                &ctx,
                &BTreeMap::new(),
                &BTreeMap::new(),
                &BTreeMap::new(),
                &[],
            )?;
        }

        match std::fs::remove_file(marker_path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    // -------------------------------------------------------------------------
    // Concurrent Slot Allocation (`0..slots`)
    // -------------------------------------------------------------------------

    /// Reads all persisted slot instances from `<workdir>/slots/slot-*.json`.
    pub fn list_slot_instances(&self) -> Result<Vec<SlotInstance>> {
        let slots_dir = self.slots_dir()?;
        let mut instances = Vec::new();
        for entry in std::fs::read_dir(&slots_dir)? {
            let path = entry?.path();
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if name.starts_with("slot-") && name.ends_with(".json") {
                let raw = std::fs::read_to_string(&path)
                    .with_context(|| format!("failed to read slot state {}", path.display()))?;
                let inst: SlotInstance = serde_json::from_str(&raw)
                    .with_context(|| format!("invalid slot state JSON in {}", path.display()))?;
                instances.push(inst);
            }
        }
        instances.sort_by_key(|i| i.slot);
        Ok(instances)
    }

    fn write_slot_instance(&self, inst: &SlotInstance) -> Result<()> {
        let path = self.slot_state_path(inst.slot)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(inst)?)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    fn remove_slot_instance(&self, slot: u8) -> Result<()> {
        for path in [self.slot_state_path(slot)?, self.slot_env_file_path(slot)?] {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    /// Tries to acquire an exclusive non-blocking lock on `slot` (`slot-<n>.lock`).
    ///
    /// Returns `Ok(None)` if another process holds the slot lock or holds a mutant lock
    /// for an orphan mutant marker on this slot. If an orphan mutant marker is found and
    /// its mutant lock is free, cleans up the mutant's remnants automatically before
    /// returning the slot lock.
    pub fn try_lock_slot(&self, slot: u8) -> Result<Option<File>> {
        let path = self.slot_lock_path(slot)?;
        let file = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("failed to open slot lock {}", path.display()))?;

        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        }

        let marker = self.mutant_marker_path(slot)?;
        if let Some(record) = read_mutant_marker(&marker)? {
            let mutant_lock = self.open_lock_file(&record.lock_name)?;
            match mutant_lock.try_lock() {
                Ok(()) => {
                    self.teardown_mutant_record(slot, &record, &marker)?;
                }
                Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
                Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
            }
        }

        Ok(Some(file))
    }

    /// Reserves one locked slot per requested SHA (blocking until all slots are available).
    ///
    /// Allocation is all-or-nothing (no deadlock between concurrent multi-SHA callers like
    /// `pair`), reuses unlocked slots already at the same SHA first, prefers free slots next,
    /// and evicts the least-recently-used unlocked slot last. Repeated SHAs in `shas` share
    /// the same reservation.
    pub fn reserve_slots(&self, shas: &[&str]) -> Result<Vec<Arc<SlotReservation>>> {
        let mut warned = false;
        loop {
            let general = self.acquire_general_lock()?;
            if let Some(reservations) = self.try_reserve_slots(shas)? {
                let mut prepared: Vec<PathBuf> = Vec::new();
                for res in &reservations {
                    if prepared.contains(&res.instance.worktree) {
                        continue;
                    }
                    if self.repo.is_some() {
                        self.prepare_clean_worktree(&res.context)?;
                    }
                    let updated = SlotInstance {
                        updated_at_ms: now_millis(),
                        ..res.instance.clone()
                    };
                    self.write_slot_instance(&updated)?;
                    prepared.push(res.instance.worktree.clone());
                }
                return Ok(reservations);
            }
            drop(general);
            if !warned {
                eprintln!(
                    "anabasis: all {} slot(s) are currently in use; waiting for one to become free",
                    self.slots
                );
                warned = true;
            }
            std::thread::sleep(SLOT_WAIT_INTERVAL);
        }
    }

    /// Single non-blocking attempt to choose, lock, and evict slots for `shas`.
    /// Caller must hold `general.lock` (or call in single-threaded tests).
    pub fn try_reserve_slots(&self, shas: &[&str]) -> Result<Option<Vec<Arc<SlotReservation>>>> {
        let Some((reservations, evict)) = self.choose_slots(shas)? else {
            return Ok(None);
        };
        for old in evict {
            self.teardown_slot_instance(&old)?;
        }
        Ok(Some(reservations))
    }

    fn choose_slots(&self, shas: &[&str]) -> Result<Option<SlotSelection>> {
        let mut distinct: Vec<&str> = Vec::new();
        for &sha in shas {
            if !distinct.contains(&sha) {
                distinct.push(sha);
            }
        }
        if distinct.len() > usize::from(self.slots) {
            bail!(
                "{} distinct SHA(s) cannot fit in {} slot(s) (--slots / slots.default)",
                distinct.len(),
                self.slots
            );
        }

        let occupied = self.list_slot_instances()?;
        let mut assigned: Vec<(&str, Arc<SlotReservation>)> = Vec::new();
        let is_taken = |slot: u8, assigned: &[(&str, Arc<SlotReservation>)]| {
            assigned.iter().any(|(_, r)| r.instance.slot == slot)
        };

        // Pass 1: reuse an unlocked slot already holding this exact SHA.
        for &sha in &distinct {
            for inst in occupied
                .iter()
                .filter(|i| i.sha == sha && i.slot < self.slots)
            {
                if is_taken(inst.slot, &assigned) {
                    continue;
                }
                if let Some(lock) = self.try_lock_slot(inst.slot)? {
                    let context = SlotContext::new(
                        &self.config,
                        inst.slot,
                        &inst.sha,
                        self.workdir.clone(),
                        inst.worktree.clone(),
                    )?;
                    assigned.push((
                        sha,
                        Arc::new(SlotReservation {
                            instance: inst.clone(),
                            context,
                            _lock: lock,
                        }),
                    ));
                    break;
                }
            }
        }

        // Pass 2: assign free slots first, then evict least-recently-used unlocked slots
        // (preferring slots holding SHAs outside the current request).
        let mut evict: Vec<SlotInstance> = Vec::new();
        for &sha in &distinct {
            if assigned.iter().any(|(s, _)| *s == sha) {
                continue;
            }
            let mut chosen: Option<(u8, File)> = None;
            for slot in 0..self.slots {
                if is_taken(slot, &assigned) || occupied.iter().any(|i| i.slot == slot) {
                    continue;
                }
                if let Some(lock) = self.try_lock_slot(slot)? {
                    chosen = Some((slot, lock));
                    break;
                }
            }
            if chosen.is_none() {
                let mut candidates: Vec<&SlotInstance> = occupied
                    .iter()
                    .filter(|i| i.slot < self.slots && !is_taken(i.slot, &assigned))
                    .collect();
                candidates.sort_by_key(|i| (distinct.contains(&i.sha.as_str()), i.updated_at_ms));
                for old in candidates {
                    if let Some(lock) = self.try_lock_slot(old.slot)? {
                        evict.push(old.clone());
                        chosen = Some((old.slot, lock));
                        break;
                    }
                }
            }

            let Some((slot, lock)) = chosen else {
                return Ok(None);
            };

            let worktree = if self.repo.is_some() {
                self.clean_worktree_candidates(sha)
                    .into_iter()
                    .find(|cand| {
                        !occupied
                            .iter()
                            .any(|i| i.worktree == *cand && !evict.iter().any(|e| e.slot == i.slot))
                            && !assigned.iter().any(|(_, r)| r.instance.worktree == *cand)
                    })
                    .context("no free worktree directory available for SHA")?
            } else {
                self.config_dir.clone()
            };

            let instance = SlotInstance {
                slot,
                sha: sha.to_string(),
                worktree: worktree.clone(),
                updated_at_ms: now_millis(),
            };
            let context =
                SlotContext::new(&self.config, slot, sha, self.workdir.clone(), worktree)?;
            assigned.push((
                sha,
                Arc::new(SlotReservation {
                    instance,
                    context,
                    _lock: lock,
                }),
            ));
        }

        let ordered = shas
            .iter()
            .map(|sha| {
                assigned
                    .iter()
                    .find(|(s, _)| s == sha)
                    .map(|(_, r)| Arc::clone(r))
                    .expect("every requested SHA received a slot")
            })
            .collect();

        Ok(Some((ordered, evict)))
    }

    // -------------------------------------------------------------------------
    // Lifecycle hook runner
    // -------------------------------------------------------------------------

    /// Runs a configured [`HookSpec`] with sanitized environment, template rendering,
    /// timeout enforcement, and redacted output capture.
    #[allow(clippy::too_many_arguments)]
    pub fn run_hook(
        &self,
        hook_name: &str,
        hook: &HookSpec,
        ctx: &SlotContext,
        flags: &BTreeMap<String, String>,
        extra_env: &BTreeMap<String, String>,
        template_extra: &BTreeMap<String, String>,
        secrets: &[String],
    ) -> Result<String> {
        for (k, v) in flags {
            env_guard::validate_env(EnvOrigin::Flag, k, v, &self.config.env_guard)?;
        }
        for (k, v) in extra_env {
            env_guard::validate_env(EnvOrigin::Env, k, v, &self.config.env_guard)?;
        }

        let random_hex = random_hex_32();
        let command_str = ctx
            .render_template(hook.command(), &random_hex, template_extra)
            .with_context(|| format!("lifecycle.{hook_name} command template"))?;

        let (cwd, timeout, hook_env) = match hook {
            HookSpec::Command(_) => (ctx.worktree.clone(), None, BTreeMap::new()),
            HookSpec::Detailed(d) => {
                let cwd = match &d.cwd {
                    Some(raw) => {
                        let rendered = ctx
                            .render_template(raw, &random_hex, template_extra)
                            .with_context(|| format!("lifecycle.{hook_name}.cwd template"))?;
                        resolve_under(&ctx.worktree, &rendered)
                    }
                    None => ctx.worktree.clone(),
                };
                let mut rendered_env = BTreeMap::new();
                for (k, v) in &d.env {
                    let val = ctx
                        .render_template(v, &random_hex, template_extra)
                        .with_context(|| format!("lifecycle.{hook_name}.env.{k} template"))?;
                    rendered_env.insert(k.clone(), val);
                }
                (cwd, d.timeout_s.map(Duration::from_secs), rendered_env)
            }
        };

        let slot_env = self.render_slot_env_with_key(ctx, &random_hex)?;
        // `lifecycle.prepare` installs dependencies (e.g. cold cache) so it does not receive
        // `dead_proxy` by default; all other hooks (`build`, `up`, `reset`, etc.) enforce it.
        let apply_dead_proxy = hook_name != "prepare";
        let dead_proxy = if apply_dead_proxy {
            env_guard::dead_proxy_env(&self.config.env_guard)
        } else {
            BTreeMap::new()
        };

        let mut cmd = runner::build_shell_command(&command_str, true);
        cmd.current_dir(&cwd).env_clear();

        // Inherit caller environment stripped of proxy variables (when dead_proxy applies)
        // and configured flag prefix so caller shell overrides never leak into isolated runs.
        let flag_prefix = self.config.env_guard.flag_prefix.as_deref();
        for (k, v) in std::env::vars() {
            let lower = k.to_ascii_lowercase();
            if apply_dead_proxy && (lower.ends_with("_proxy") || lower == "proxy") {
                continue;
            }
            if let Some(fp) = flag_prefix
                && k.starts_with(fp)
            {
                continue;
            }
            cmd.env(k, v);
        }

        // Apply environment in ascending precedence order:
        // 1. Reproduction flags & extra env (including fake provider URLs)
        // 2. Anabasis slot metadata convenience vars
        // 3. Rendered `slots.env` (always overrides conflicting reproduction flags/env)
        // 4. Hook-specific `env`
        // 5. Dead proxy (highest precedence when active: never bypassed)
        cmd.envs(flags);
        cmd.envs(extra_env);
        cmd.env("ANABASIS_SLOT", ctx.slot.to_string());
        cmd.env("ANABASIS_SHA", &ctx.sha);
        cmd.env("ANABASIS_WORKDIR", &ctx.workdir);
        cmd.env("ANABASIS_WORKTREE", &ctx.worktree);
        if let Some(services) = template_extra.get("services") {
            cmd.env("ANABASIS_SERVICES", services);
        }
        if let Some(env_file) = template_extra.get("env_file") {
            cmd.env("ANABASIS_ENV_FILE", env_file);
        }
        cmd.envs(&slot_env);
        cmd.envs(&hook_env);
        if apply_dead_proxy {
            cmd.envs(&dead_proxy);
        }

        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let output = run_command_with_timeout(cmd, timeout)
            .with_context(|| format!("failed to run lifecycle.{hook_name} hook"))?;

        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let redacted = redact::text(&redact::marked(combined.trim(), HOOK_OUTPUT_CAP), secrets);

        if !output.status.success() {
            if redacted.is_empty() {
                bail!("lifecycle.{hook_name} exited with {}", output.status);
            }
            bail!(
                "lifecycle.{hook_name} exited with {}:\n{redacted}",
                output.status
            );
        }
        Ok(redacted)
    }

    fn render_slot_env_with_key(
        &self,
        ctx: &SlotContext,
        random_hex: &str,
    ) -> Result<BTreeMap<String, String>> {
        let Some(slots_cfg) = &self.config.slots else {
            return Ok(BTreeMap::new());
        };
        let empty = BTreeMap::new();
        let mut out = BTreeMap::new();
        for (k, v) in &slots_cfg.env {
            let rendered = ctx
                .render_template(v, random_hex, &empty)
                .with_context(|| format!("slots.env.{k}"))?;
            out.insert(k.clone(), rendered);
        }
        Ok(out)
    }

    // -------------------------------------------------------------------------
    // Postgres template DB & unprivileged role management
    // -------------------------------------------------------------------------

    /// Queries the current Postgres template database status for `ctx`.
    pub fn template_status(&self, ctx: &SlotContext) -> Result<TemplateStatus> {
        let Some(db) = &self.config.database else {
            return Ok(TemplateStatus::Missing);
        };
        let Some(template_name) = &db.template else {
            return Ok(TemplateStatus::Missing);
        };
        validate_pg_ident(template_name, "database.template")?;
        let Some(admin_url) = ctx.database_admin_url(&self.config)? else {
            return Ok(TemplateStatus::Missing);
        };

        let Ok(mut admin) = postgres::Client::connect(&admin_url, postgres::NoTls) else {
            return Ok(TemplateStatus::Missing);
        };
        let row = admin.query_opt(
            "SELECT coalesce(shobj_description(oid, 'pg_database'), '') FROM pg_database WHERE datname = $1",
            &[template_name],
        )?;
        let comment: Option<String> = row.map(|r| r.get(0));
        Ok(TemplateStatus::from_comment(comment.as_deref(), &ctx.sha))
    }

    /// Ensures the clean Postgres template DB exists and matches `ctx.sha`.
    ///
    /// When `allow_create` is `false` (used by mutant runs — Lesson U4), a missing or
    /// mismatched template fails immediately without touching infrastructure.
    pub fn ensure_template(
        &self,
        ctx: &SlotContext,
        required_services: &[String],
        allow_create: bool,
    ) -> Result<Option<String>> {
        let Some(db) = &self.config.database else {
            return Ok(None);
        };
        let Some(template_name) = &db.template else {
            return Ok(None);
        };
        validate_pg_ident(template_name, "database.template")?;
        let dbname = db
            .database
            .as_deref()
            .ok_or_else(|| anyhow!("database.template requires database.database"))?;
        validate_pg_ident(dbname, "database.database")?;
        validate_pg_ident(&db.schema, "database.schema")?;

        let status = self.template_status(ctx)?;
        if status == TemplateStatus::MatchesSha {
            return Ok(None);
        }
        if !allow_create {
            bail!(
                "database template '{template_name}' on slot {} is not at SHA {} ({status:?}); refusing to recreate template (allow_create = false)",
                ctx.slot,
                short_sha(&ctx.sha)
            );
        }

        // Rebuild slot infrastructure cleanly before taking a fresh template snapshot.
        if let Some(teardown) = self
            .config
            .lifecycle
            .as_ref()
            .and_then(|l| l.teardown.as_ref())
        {
            self.run_hook(
                "teardown",
                teardown,
                ctx,
                &BTreeMap::new(),
                &BTreeMap::new(),
                &BTreeMap::new(),
                &[],
            )?;
        }

        let custom_template_hook = self
            .config
            .lifecycle
            .as_ref()
            .and_then(|l| l.template.as_ref());

        if let Some(tpl_hook) = custom_template_hook {
            self.run_hook(
                "template",
                tpl_hook,
                ctx,
                &BTreeMap::new(),
                &BTreeMap::new(),
                &BTreeMap::new(),
                &[],
            )?;
        } else {
            let empty_env_file =
                self.write_slot_env_file(ctx.slot, &BTreeMap::new(), &BTreeMap::new())?;
            let tpl_extra = BTreeMap::from([
                ("services".to_string(), required_services.join(" ")),
                ("env_file".to_string(), empty_env_file.display().to_string()),
            ]);
            if let Some(up_hook) = self.config.lifecycle.as_ref().and_then(|l| l.up.as_ref()) {
                self.run_hook(
                    "up",
                    up_hook,
                    ctx,
                    &BTreeMap::new(),
                    &BTreeMap::new(),
                    &tpl_extra,
                    &[],
                )?;
            }
            if let Some(down_hook) = self.config.lifecycle.as_ref().and_then(|l| l.down.as_ref()) {
                self.run_hook(
                    "down",
                    down_hook,
                    ctx,
                    &BTreeMap::new(),
                    &BTreeMap::new(),
                    &BTreeMap::new(),
                    &[],
                )?;
            }
        }

        let admin_url = ctx.database_admin_url(&self.config)?.ok_or_else(|| {
            anyhow!("database.template requires database.admin_url or database.port")
        })?;
        let mut admin = postgres::Client::connect(&admin_url, postgres::NoTls)
            .context("failed to connect to Postgres admin database to build template")?;

        if db.role.is_some() {
            ensure_unprivileged_role(&mut admin, db)?;
            let db_admin_url = ctx
                .database_admin_url_for_db(&self.config, dbname)?
                .unwrap_or_else(|| override_pg_dbname(&admin_url, dbname));
            let mut db_admin = postgres::Client::connect(&db_admin_url, postgres::NoTls)
                .with_context(|| {
                    format!("failed to connect to database '{dbname}' for role grants")
                })?;
            grant_role_on_database(&mut db_admin, db)?;
            let _ = db_admin.close();
        }

        if custom_template_hook.is_none() {
            // Ensure no lingering sessions remain attached to the source database
            // before taking the template snapshot (`CREATE DATABASE ... TEMPLATE`).
            terminate_db_backends(&mut admin, dbname)?;
            admin.batch_execute(&format!(
                "DROP DATABASE IF EXISTS {template_name} WITH (FORCE)"
            ))?;
            admin.batch_execute(&format!(
                "CREATE DATABASE {template_name} TEMPLATE {dbname}"
            ))?;
        }
        admin.batch_execute(&format!(
            "COMMENT ON DATABASE {template_name} IS '{}'",
            escape_pg_literal(&ctx.sha)
        ))?;

        Ok(Some(format!(
            "database template '{template_name}' created for {} (was {status:?})",
            short_sha(&ctx.sha)
        )))
    }

    /// Recreates the slot's target Postgres database from its clean template DB and
    /// guarantees the unprivileged role has schema/table/sequence grants.
    pub fn clone_from_template(&self, ctx: &SlotContext) -> Result<Option<String>> {
        let Some(db) = &self.config.database else {
            return Ok(None);
        };
        let Some(template_name) = &db.template else {
            return Ok(None);
        };
        validate_pg_ident(template_name, "database.template")?;
        let dbname = db
            .database
            .as_deref()
            .ok_or_else(|| anyhow!("database.template requires database.database"))?;
        validate_pg_ident(dbname, "database.database")?;

        let status = self.template_status(ctx)?;
        if status != TemplateStatus::MatchesSha {
            bail!(
                "database template '{template_name}' on slot {} is not at SHA {} ({status:?})",
                ctx.slot,
                short_sha(&ctx.sha)
            );
        }

        let admin_url = ctx.database_admin_url(&self.config)?.ok_or_else(|| {
            anyhow!("database.template requires database.admin_url or database.port")
        })?;
        let mut admin = postgres::Client::connect(&admin_url, postgres::NoTls)
            .context("failed to connect to Postgres admin database for template clone")?;

        if db.role.is_some() {
            ensure_unprivileged_role(&mut admin, db)?;
        }

        // Separate batch_execute calls: DROP DATABASE / CREATE DATABASE cannot run inside
        // an implicit multi-statement transaction block.
        admin.batch_execute(&format!("DROP DATABASE IF EXISTS {dbname} WITH (FORCE)"))?;
        admin.batch_execute(&format!(
            "CREATE DATABASE {dbname} TEMPLATE {template_name}"
        ))?;

        if db.role.is_some() {
            let db_admin_url = ctx
                .database_admin_url_for_db(&self.config, dbname)?
                .unwrap_or_else(|| override_pg_dbname(&admin_url, dbname));
            let mut db_admin = postgres::Client::connect(&db_admin_url, postgres::NoTls)
                .with_context(|| {
                    format!("failed to connect to cloned database '{dbname}' for role grants")
                })?;
            grant_role_on_database(&mut db_admin, db)?;
        }

        Ok(Some(format!(
            "{dbname} cloned from {template_name} ({})",
            short_sha(&ctx.sha)
        )))
    }

    // -------------------------------------------------------------------------
    // Post-up verification (healthcheck + dead_proxy)
    // -------------------------------------------------------------------------

    /// Verifies that every requested service passes its configured healthcheck (or listens
    /// on its configured port) and, when `pid_file` is set, satisfies `env_guard.dead_proxy`.
    pub fn verify_services_up(
        &self,
        ctx: &SlotContext,
        required_services: &[String],
    ) -> Result<BTreeMap<String, ResolvedService>> {
        let mut resolved = BTreeMap::new();
        for svc_name in required_services {
            let svc_cfg = self
                .config
                .services
                .get(svc_name)
                .ok_or_else(|| anyhow!("unknown service '{svc_name}'"))?;
            let base_url = ctx.service_url(svc_name)?;

            if let Some(hc) = &svc_cfg.healthcheck {
                runner::wait_for_healthcheck(&base_url, hc, None)
                    .with_context(|| format!("service '{svc_name}' healthcheck"))?;
            } else if let Some(&port) = ctx.service_ports.get(svc_name) {
                wait_for_port_open(port, DEFAULT_PORT_WAIT_TIMEOUT)
                    .with_context(|| format!("service '{svc_name}' port readiness"))?;
            }

            let log_file = svc_cfg
                .log_file
                .as_deref()
                .map(|p| ctx.resolve_worktree_path(p))
                .transpose()?;
            let pid_file = svc_cfg
                .pid_file
                .as_deref()
                .map(|p| ctx.resolve_worktree_path(p))
                .transpose()?;

            let pid = pid_file.as_deref().and_then(read_pid_file);

            if let Some(pid) = pid {
                env_guard::check_process_dead_proxy(pid, &self.config.env_guard).with_context(
                    || format!("service '{svc_name}' (pid {pid}) dead_proxy check"),
                )?;
            }

            resolved.insert(
                svc_name.clone(),
                ResolvedService {
                    name: svc_name.clone(),
                    base_url,
                    log_file,
                    pid_file,
                    pid,
                },
            );
        }
        Ok(resolved)
    }

    // -------------------------------------------------------------------------
    // Clean-run entrypoint (`Workbench::run_once`)
    // -------------------------------------------------------------------------

    /// Executes one clean reproduction run, transparently supporting both Level 1 and
    /// Level 2 configurations.
    ///
    /// - Level 1 (no `repo`/`slots`/`lifecycle` and `opts.sha.is_none()`): delegates to
    ///   [`runner::run_level1_with_spec_dir`].
    /// - Level 2: resolves SHA (when `repo` is configured), reserves or reuses a slot,
    ///   prepares the clean worktree, runs `ensure_template` / `build` / `reset` /
    ///   `clone_from_template` / Redis `FLUSHALL`, starts fake providers, writes
    ///   `{{env_file}}`, runs `lifecycle.up` (or managed `ServiceConfig.start`), verifies
    ///   healthchecks and dead-proxy, executes [`runner::execute`], and cleanly stops
    ///   services and fake providers on exit.
    pub fn run_once(&self, spec: &ReproductionSpec, opts: RunOnceOptions<'_>) -> Result<RunResult> {
        if opts.sha.is_some() && self.repo.is_none() {
            bail!(
                "'anabasis run --sha {}' requires Level 2 configuration with 'repo' (or --repo)",
                opts.sha.unwrap_or_default()
            );
        }

        if !self.config.is_level2() && opts.sha.is_none() && opts.reservation.is_none() {
            let mut result = runner::run_level1_full(
                spec,
                &self.config,
                &self.config_dir,
                &self.workdir,
                opts.spec_dir,
                opts.out_dir,
                opts.skip_formal,
                opts.reused_containers,
            )?;
            if opts.generate_replay {
                attach_run_replay(spec, &mut result, None);
            }
            return Ok(result);
        }

        // Level 2 path: reuse caller's reservation or reserve a fresh slot.
        let owned_reservation: Option<Arc<SlotReservation>> = if opts.reservation.is_some() {
            None
        } else {
            let resolved_sha = if let Some(sha_ref) = opts.sha {
                self.resolve_sha(sha_ref)?
            } else if self.repo.is_some() {
                self.resolve_sha("HEAD")?
            } else {
                String::new()
            };
            let mut reserved = self.reserve_slots(&[resolved_sha.as_str()])?;
            reserved.pop()
        };

        let reservation = opts
            .reservation
            .or(owned_reservation.as_deref())
            .expect("reservation is present");

        let ctx = match opts.worktree_override {
            Some(wt) => SlotContext::new(
                &self.config,
                reservation.instance.slot,
                &reservation.instance.sha,
                self.workdir.clone(),
                wt.to_path_buf(),
            )?,
            None => reservation.context.fresh_run(),
        };

        let mut result = self.run_once_in_context(spec, &ctx, &opts)?;
        if opts.generate_replay {
            let sha_opt = (!ctx.sha.is_empty()).then_some(ctx.sha.as_str());
            attach_run_replay(spec, &mut result, sha_opt);
        }
        Ok(result)
    }

    fn run_once_in_context(
        &self,
        spec: &ReproductionSpec,
        ctx: &SlotContext,
        opts: &RunOnceOptions<'_>,
    ) -> Result<RunResult> {
        let evidence_dir = match opts.out_dir {
            Some(dir) => {
                std::fs::create_dir_all(dir)
                    .with_context(|| format!("failed to create evidence dir {}", dir.display()))?;
                dir.to_path_buf()
            }
            None => create_unique_dir(
                &self.evidence_root(),
                &format!("run-{}-{}", utc_timestamp(), spec.id),
            )?,
        };

        let fail_early = |reason: String| -> Result<RunResult> {
            Ok(runner::early_inconclusive_stage(
                spec,
                &evidence_dir,
                "level 2 lifecycle",
                reason,
            ))
        };

        let required_services = runner::infer_required_services(spec, &self.config);
        let pids_dir = self.provider_pids_dir(ctx.slot, &ctx.worktree)?;
        if let Err(e) = provider::cleanup_leftovers(&pids_dir) {
            return fail_early(format!("provider leftover cleanup: {e:#}"));
        }

        // 1. Stop any running services on this slot and clear old service log files.
        if let Some(down_hook) = self.config.lifecycle.as_ref().and_then(|l| l.down.as_ref())
            && let Err(e) = self.run_hook(
                "down",
                down_hook,
                ctx,
                &BTreeMap::new(),
                &BTreeMap::new(),
                &BTreeMap::new(),
                &[],
            )
        {
            return fail_early(format!("pre-run down: {e:#}"));
        }
        if let Err(e) = self.clear_service_logs(ctx) {
            return fail_early(format!("clear service logs: {e:#}"));
        }

        // 1b. Start managed isolated containers / compose (if configured), reusing any
        // suite-scoped containers already owned by the caller's worker/slot.
        let _running_containers = match RunningContainers::start_for_run(
            &self.config,
            ctx,
            &self.config_dir,
            opts.reused_containers,
        ) {
            Ok(c) => c,
            Err(e) => return fail_early(format!("containers startup: {e:#}")),
        };

        // 2. Ensure Postgres template DB exists and matches this SHA.
        if let Err(e) = self.ensure_template(ctx, &required_services, opts.allow_template_create) {
            return fail_early(format!("database template: {e:#}"));
        }

        // 3. Optional build hook (runs on mutant worktrees or once per clean worktree/SHA).
        if let Some(build_hook) = self
            .config
            .lifecycle
            .as_ref()
            .and_then(|l| l.build.as_ref())
        {
            let build_key = format!("{}:{}", ctx.sha, required_services.join(","));
            let stamp = self.build_stamp_path(&ctx.worktree);
            let needs_build = opts.run_build
                || opts.worktree_override.is_some()
                || std::fs::read_to_string(&stamp).ok().as_deref() != Some(build_key.as_str());
            if needs_build {
                let extra = BTreeMap::from([("services".to_string(), required_services.join(" "))]);
                if let Err(e) = self.run_hook(
                    "build",
                    build_hook,
                    ctx,
                    &BTreeMap::new(),
                    &BTreeMap::new(),
                    &extra,
                    &[],
                ) {
                    return fail_early(format!("build: {e:#}"));
                }
                if opts.worktree_override.is_none() {
                    if let Some(parent) = stamp.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let _ = std::fs::write(&stamp, &build_key);
                }
            }
        }

        // 4. Optional ephemeral infra reset hook (e.g. recreate Kafka/Zookeeper).
        if let Some(reset_hook) = self
            .config
            .lifecycle
            .as_ref()
            .and_then(|l| l.reset.as_ref())
            && let Err(e) = self.run_hook(
                "reset",
                reset_hook,
                ctx,
                &BTreeMap::new(),
                &BTreeMap::new(),
                &BTreeMap::new(),
                &[],
            )
        {
            return fail_early(format!("reset: {e:#}"));
        }

        // 5. Clone clean database from template (if configured).
        if let Err(e) = self.clone_from_template(ctx) {
            return fail_early(format!("database clone: {e:#}"));
        }

        // 6. Flush Redis on reset (if configured).
        let redis_endpoint = match ctx.redis_endpoint(&self.config) {
            Ok(ep) => ep,
            Err(e) => return fail_early(format!("redis config: {e:#}")),
        };
        if let (Some(redis_cfg), Some(ep)) = (&self.config.redis, &redis_endpoint)
            && redis_cfg.flush_on_reset
            && let Err(e) = ep.flushall()
        {
            return fail_early(format!("redis flush_on_reset: {e:#}"));
        }

        // 7. Start fake providers (loopback-only, shifted by slot offset).
        let search_roots = [&ctx.worktree as &Path, &self.config_dir as &Path];
        let running_providers: Option<RunningProviders> = if spec.requires.providers.is_empty() {
            None
        } else {
            match provider::start_providers(
                &spec.requires.providers,
                &self.config.providers,
                &self.config.env_guard,
                ctx.provider_port_base,
                &search_roots,
                &pids_dir,
                &evidence_dir,
            ) {
                Ok(p) => Some(p),
                Err(e) => return fail_early(format!("providers: {e:#}")),
            }
        };

        let merged_chaos = chaos::merge_chaos_configs(
            &self.config.chaos_providers,
            &spec.requires.chaos_providers,
        );
        let running_chaos: Option<RunningChaosProviders> = if merged_chaos.is_empty() {
            None
        } else {
            match chaos::start_chaos_providers(
                &merged_chaos,
                &self.config.env_guard,
                |base| self.config.slot_port(base, ctx.slot),
                Some(&evidence_dir),
            ) {
                Ok(c) => Some(c),
                Err(e) => return fail_early(format!("chaos providers: {e:#}")),
            }
        };

        let mut provider_env = running_providers
            .as_ref()
            .map(RunningProviders::env_vars)
            .unwrap_or_default();
        if let Some(chaos) = &running_chaos {
            provider_env.extend(chaos.env_vars());
        }
        let provider_records = running_providers
            .as_ref()
            .map(|p| p.records.clone())
            .unwrap_or_default();

        let mut applied_env = spec.requires.env.clone();
        applied_env.extend(provider_env);

        // 8. Generate env_file and start services (via `lifecycle.up` or `ServiceConfig.start`).
        let env_file_path =
            match self.write_slot_env_file(ctx.slot, &spec.requires.flags, &applied_env) {
                Ok(p) => p,
                Err(e) => return fail_early(format!("write env_file: {e:#}")),
            };

        let mut _up_guard: Option<Level2ServicesGuard> = None;
        let mut managed_children: Vec<SlotManagedChild> = Vec::new();

        if let Some(up_hook) = self.config.lifecycle.as_ref().and_then(|l| l.up.as_ref()) {
            let tpl_extra = BTreeMap::from([
                ("services".to_string(), required_services.join(" ")),
                ("env_file".to_string(), env_file_path.display().to_string()),
            ]);
            // Arm the teardown guard BEFORE running `up` so partial startups are stopped cleanly.
            _up_guard = Some(Level2ServicesGuard {
                workbench: self.clone(),
                ctx: ctx.clone(),
                env_file: env_file_path.clone(),
            });
            if let Err(e) = self.run_hook(
                "up",
                up_hook,
                ctx,
                &spec.requires.flags,
                &applied_env,
                &tpl_extra,
                &[],
            ) {
                return fail_early(format!("up: {e:#}"));
            }
        } else {
            // Level 2 config without `lifecycle.up`: fall back to `ServiceConfig.start` on shifted ports.
            for svc_name in &required_services {
                let Some(svc_cfg) = self.config.services.get(svc_name) else {
                    return fail_early(format!("unknown service '{svc_name}'"));
                };
                if let Some(start_cmd) = &svc_cfg.start {
                    match self.start_slot_managed_service(
                        svc_name,
                        svc_cfg,
                        start_cmd,
                        ctx,
                        &evidence_dir,
                        &spec.requires.flags,
                        &applied_env,
                    ) {
                        Ok(child) => managed_children.push(child),
                        Err(e) => {
                            stop_managed_children(&mut managed_children);
                            return fail_early(format!("service '{svc_name}' startup: {e:#}"));
                        }
                    }
                }
            }
        }

        // 9. Post-up verification (healthchecks + dead-proxy via pid_file).
        let mut resolved_services = match self.verify_services_up(ctx, &required_services) {
            Ok(s) => s,
            Err(e) => {
                stop_managed_children(&mut managed_children);
                return fail_early(format!("post-up verification: {e:#}"));
            }
        };
        for child in &managed_children {
            if let Some(svc) = resolved_services.get_mut(&child.name) {
                svc.pid = Some(child.child.id());
            }
        }

        let database_url = match ctx.database_url(&self.config) {
            Ok(u) => u,
            Err(e) => {
                stop_managed_children(&mut managed_children);
                return fail_early(format!("database config: {e:#}"));
            }
        };

        let resolved_aws = match &self.config.aws {
            Some(aws_cfg) => match ResolvedAwsConfig::resolve(aws_cfg, ctx, &self.config.env_guard)
            {
                Ok(resolved) => Some(resolved),
                Err(e) => {
                    stop_managed_children(&mut managed_children);
                    return fail_early(format!("aws config: {e:#}"));
                }
            },
            None => None,
        };
        let runtime_templates = ctx.runtime_templates(resolved_aws.as_ref());

        if let Some(chaos) = &running_chaos {
            let svc_urls: BTreeMap<String, String> = resolved_services
                .iter()
                .map(|(k, v)| (k.clone(), v.base_url.clone()))
                .collect();
            chaos.set_service_urls(&svc_urls);
        }

        let chaos_handles = running_chaos
            .as_ref()
            .map(RunningChaosProviders::handles)
            .unwrap_or_default();

        let target = RunTarget {
            root_dir: ctx.worktree.clone(),
            config_dir: self.config_dir.clone(),
            spec_dir: opts.spec_dir.map(Path::to_path_buf),
            services: resolved_services,
            database_url,
            redis: redis_endpoint,
            aws: resolved_aws,
            runtime_templates,
            providers: provider_records,
            chaos_providers: chaos_handles,
            applied_flags: spec.requires.flags.clone(),
            applied_env,
            sha: (!ctx.sha.is_empty()).then(|| ctx.sha.clone()),
            slot: ctx.slot,
            require_git_tracked_files: ctx.worktree.join(".git").exists(),
            skip_formal: opts.skip_formal,
        };

        let result = runner::execute(spec, &self.config, &target, &evidence_dir);

        // Tear down services, containers, fake providers, and chaos providers before returning.
        stop_managed_children(&mut managed_children);
        drop(_up_guard);
        drop(_running_containers);
        drop(running_providers);
        drop(running_chaos);
        let _ = std::fs::remove_file(&env_file_path);

        result
    }

    fn clear_service_logs(&self, ctx: &SlotContext) -> Result<()> {
        for svc in self.config.services.values() {
            if let Some(raw_log) = &svc.log_file {
                let path = ctx.resolve_worktree_path(raw_log)?;
                match std::fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        Ok(())
    }

    fn write_slot_env_file(
        &self,
        slot: u8,
        flags: &BTreeMap<String, String>,
        extra_env: &BTreeMap<String, String>,
    ) -> Result<PathBuf> {
        let path = self.slot_env_file_path(slot)?;
        let slot_reserved_keys = self.config.slots.as_ref().map(|s| &s.env);
        let mut merged = BTreeMap::new();
        for (k, v) in flags {
            if slot_reserved_keys.is_none_or(|m| !m.contains_key(k)) {
                merged.insert(k.clone(), v.clone());
            }
        }
        for (k, v) in extra_env {
            if slot_reserved_keys.is_none_or(|m| !m.contains_key(k)) {
                merged.insert(k.clone(), v.clone());
            }
        }
        for (k, v) in env_guard::dead_proxy_env(&self.config.env_guard) {
            merged.insert(k, v);
        }

        let mut content = String::new();
        for (k, v) in &merged {
            #[cfg(unix)]
            {
                let escaped = v.replace('\'', "'\\''");
                content.push_str(&format!("export {k}='{escaped}'\n"));
            }
            #[cfg(not(unix))]
            {
                content.push_str(&format!("{k}={v}\n"));
            }
        }
        std::fs::write(&path, content)
            .with_context(|| format!("failed to write env_file {}", path.display()))?;
        Ok(path)
    }

    #[allow(clippy::too_many_arguments)]
    fn start_slot_managed_service(
        &self,
        name: &str,
        svc: &ServiceConfig,
        start_cmd: &str,
        ctx: &SlotContext,
        evidence_dir: &Path,
        flags: &BTreeMap<String, String>,
        extra_env: &BTreeMap<String, String>,
    ) -> Result<SlotManagedChild> {
        let port = ctx.service_ports.get(name).copied();
        if let Some(p) = port
            && provider::is_port_busy(p)
        {
            bail!("service '{name}' loopback port 127.0.0.1:{p} is already in use before start");
        }

        let cwd = match &svc.cwd {
            Some(c) => ctx.resolve_worktree_path(c)?,
            None => ctx.worktree.clone(),
        };
        let log_file = match &svc.log_file {
            Some(l) => ctx.resolve_worktree_path(l)?,
            None => evidence_dir.join(format!("service-{name}.log")),
        };
        if let Some(parent) = log_file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let log_out = File::create(&log_file)?;
        let log_err = log_out.try_clone()?;

        let pid_file = svc
            .pid_file
            .as_deref()
            .map(|p| ctx.resolve_worktree_path(p))
            .transpose()?;

        let mut env = ctx.render_slot_env(&self.config)?;
        if let Some(p) = port {
            env.insert("PORT".to_string(), p.to_string());
        }
        let empty = BTreeMap::new();
        for (k, v) in &svc.env {
            let mut val = ctx.render_template(v, "", &empty)?;
            if let Some(p) = port {
                val = val.replace("{{port}}", &p.to_string());
            }
            env.insert(k.clone(), val);
        }
        for (k, v) in flags {
            env.insert(k.clone(), v.clone());
        }
        for (k, v) in extra_env {
            env.insert(k.clone(), v.clone());
        }
        for (k, v) in env_guard::dead_proxy_env(&self.config.env_guard) {
            env.insert(k, v);
        }

        let rendered_cmd = ctx.render_template(start_cmd, "", &empty)?;
        let mut cmd = runner::build_shell_command(&rendered_cmd, true);
        cmd.current_dir(&cwd)
            .envs(&env)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_out))
            .stderr(Stdio::from(log_err));

        let child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn start command for service '{name}'"))?;

        if let Some(pf) = &pid_file {
            if let Some(parent) = pf.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let _ = std::fs::write(pf, child.id().to_string());
        }

        let stop_cmd = svc
            .stop
            .as_deref()
            .map(|s| ctx.render_template(s, "", &empty))
            .transpose()?;

        Ok(SlotManagedChild {
            name: name.to_string(),
            child,
            stop_cmd,
            cwd,
            pid_file,
        })
    }

    // -------------------------------------------------------------------------
    // Teardown (`anabasis down [--slot N]`)
    // -------------------------------------------------------------------------

    /// Tears down idle slots (or a specific `--slot N` when given).
    ///
    /// - In Level 2: acquires `general.lock`, skips any slot currently held by another
    ///   process, stops leftover fake providers, runs `lifecycle.down` and
    ///   `lifecycle.teardown`, and removes persisted slot metadata.
    /// - In Level 1: cleans up leftover fake providers, runs `ServiceConfig.stop` commands,
    ///   and stops any processes referenced by `ServiceConfig.pid_file`.
    pub fn down_slots(&self, target_slot: Option<u8>) -> Result<Vec<String>> {
        if let Some(slot) = target_slot
            && slot >= MAX_SLOTS_LIMIT
        {
            bail!("--slot {slot} is out of range (must be < {MAX_SLOTS_LIMIT})");
        }

        if !self.config.is_level2() {
            if let Some(slot) = target_slot
                && slot != 0
            {
                bail!(
                    "--slot {slot} requires Level 2 slots configuration (Level 1 only uses slot 0)"
                );
            }
            return self.down_level1();
        }

        let _general = self.acquire_general_lock()?;
        let instances = self.list_slot_instances()?;
        let mut lines = Vec::new();

        match target_slot {
            Some(slot) => {
                if let Some(inst) = instances.into_iter().find(|i| i.slot == slot) {
                    match self.try_lock_slot(slot)? {
                        Some(_lock) => {
                            self.teardown_slot_instance(&inst)?;
                            lines.push(format!(
                                "slot {} ({}) torn down",
                                inst.slot,
                                inst.worktree.display()
                            ));
                        }
                        None => lines.push(format!(
                            "slot {} ({}) is in use by another process; skipped",
                            inst.slot,
                            inst.worktree.display()
                        )),
                    }
                } else {
                    match self.try_lock_slot(slot)? {
                        Some(_lock) => {
                            let synthetic = SlotInstance {
                                slot,
                                sha: String::new(),
                                worktree: self.config_dir.clone(),
                                updated_at_ms: 0,
                            };
                            let ran_hook = self
                                .config
                                .lifecycle
                                .as_ref()
                                .is_some_and(|l| l.down.is_some() || l.teardown.is_some());
                            if ran_hook {
                                self.teardown_slot_instance(&synthetic)?;
                                lines.push(format!("slot {slot} torn down"));
                            } else {
                                lines.push(format!("slot {slot} is not active"));
                            }
                        }
                        None => {
                            lines.push(format!("slot {slot} is in use by another process; skipped"))
                        }
                    }
                }
            }
            None => {
                for inst in instances {
                    match self.try_lock_slot(inst.slot)? {
                        Some(_lock) => {
                            self.teardown_slot_instance(&inst)?;
                            lines.push(format!(
                                "slot {} ({}) torn down",
                                inst.slot,
                                inst.worktree.display()
                            ));
                        }
                        None => lines.push(format!(
                            "slot {} ({}) is in use by another process; skipped",
                            inst.slot,
                            inst.worktree.display()
                        )),
                    }
                }
            }
        }

        if !self.config.containers.is_empty() || self.config.compose.is_some() {
            let removed = containers::remove_managed_containers(target_slot)?;
            for id in removed {
                lines.push(format!("managed container '{id}' removed"));
            }
        }

        Ok(lines)
    }

    fn teardown_slot_instance(&self, inst: &SlotInstance) -> Result<()> {
        let pids_dir = self.provider_pids_dir(inst.slot, &inst.worktree)?;
        provider::cleanup_leftovers(&pids_dir)?;

        let effective_worktree = if inst.worktree.exists() {
            inst.worktree.clone()
        } else {
            self.config_dir.clone()
        };
        let ctx = SlotContext::new(
            &self.config,
            inst.slot,
            &inst.sha,
            self.workdir.clone(),
            effective_worktree,
        )?;

        if let Some(down_hook) = self.config.lifecycle.as_ref().and_then(|l| l.down.as_ref()) {
            self.run_hook(
                "down",
                down_hook,
                &ctx,
                &BTreeMap::new(),
                &BTreeMap::new(),
                &BTreeMap::new(),
                &[],
            )?;
        }
        if let Some(teardown_hook) = self
            .config
            .lifecycle
            .as_ref()
            .and_then(|l| l.teardown.as_ref())
        {
            self.run_hook(
                "teardown",
                teardown_hook,
                &ctx,
                &BTreeMap::new(),
                &BTreeMap::new(),
                &BTreeMap::new(),
                &[],
            )?;
        }
        self.remove_slot_instance(inst.slot)?;
        Ok(())
    }

    fn down_level1(&self) -> Result<Vec<String>> {
        let mut lines = Vec::new();
        let pids_dir = self.workdir.join("pids/providers");
        provider::cleanup_leftovers(&pids_dir)?;

        for (name, svc) in &self.config.services {
            let mut stopped = false;
            if let Some(stop_cmd) = &svc.stop {
                let cwd = svc
                    .cwd
                    .as_deref()
                    .map(|p| resolve_under(&self.config_dir, p))
                    .unwrap_or_else(|| self.config_dir.clone());
                let out = runner::run_shell_command(stop_cmd, &cwd, &BTreeMap::new())?;
                if !out.status.success() {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    bail!(
                        "service '{name}' stop command failed ({}): {}",
                        out.status,
                        redact::redact_text(stderr.trim())
                    );
                }
                stopped = true;
            }
            if let Some(raw_pid) = &svc.pid_file {
                let pf = resolve_under(&self.config_dir, raw_pid);
                if let Some(pid) = read_pid_file(&pf) {
                    terminate_pid(pid);
                    let _ = std::fs::remove_file(&pf);
                    stopped = true;
                }
            }
            if stopped {
                lines.push(format!("service '{name}' stopped"));
            }
        }
        if !self.config.containers.is_empty() || self.config.compose.is_some() {
            let removed = containers::remove_managed_containers(Some(0))?;
            for id in removed {
                lines.push(format!("managed container '{id}' removed"));
            }
        }
        Ok(lines)
    }
}

// -----------------------------------------------------------------------------
// RAII cleanup guards for Level 2 services
// -----------------------------------------------------------------------------

struct Level2ServicesGuard {
    workbench: Workbench,
    ctx: SlotContext,
    env_file: PathBuf,
}

impl Drop for Level2ServicesGuard {
    fn drop(&mut self) {
        if let Some(down_hook) = self
            .workbench
            .config
            .lifecycle
            .as_ref()
            .and_then(|l| l.down.as_ref())
            && let Err(e) = self.workbench.run_hook(
                "down",
                down_hook,
                &self.ctx,
                &BTreeMap::new(),
                &BTreeMap::new(),
                &BTreeMap::new(),
                &[],
            )
        {
            eprintln!(
                "anabasis: failed to run lifecycle.down on slot {} ({e:#})",
                self.ctx.slot
            );
        }
        let _ = std::fs::remove_file(&self.env_file);
    }
}

struct SlotManagedChild {
    name: String,
    child: Child,
    stop_cmd: Option<String>,
    cwd: PathBuf,
    pid_file: Option<PathBuf>,
}

fn stop_managed_children(children: &mut Vec<SlotManagedChild>) {
    for handle in children.iter_mut().rev() {
        if let Some(stop_cmd) = &handle.stop_cmd {
            let _ = runner::run_shell_command(stop_cmd, &handle.cwd, &BTreeMap::new());
        }
        let _ = handle.child.kill();
        let _ = handle.child.wait();
        if let Some(pf) = &handle.pid_file {
            let _ = std::fs::remove_file(pf);
        }
    }
    children.clear();
}

// -----------------------------------------------------------------------------
// Git, Postgres, Process, and Randomness helpers
// -----------------------------------------------------------------------------

/// Runs `git -C <dir> <args...>` and returns trimmed stdout on success.
pub fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .with_context(|| format!("failed to execute git {}", args.join(" ")))?;
    if !output.status.success() {
        bail!(
            "git {} failed in {}: {}",
            args.join(" "),
            dir.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Runs `git -C <dir> <args...>` piping `input` to stdin on a dedicated thread
/// (avoiding pipe deadlocks on large outputs) and returns the raw [`Output`].
pub fn git_with_stdin(dir: &Path, args: &[&str], input: &[u8]) -> Result<Output> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to spawn git {}", args.join(" ")))?;
    let mut stdin = child.stdin.take().expect("piped git stdin");
    let data = input.to_vec();
    let writer = std::thread::spawn(move || stdin.write_all(&data));
    let output = child.wait_with_output()?;
    let write_res = writer
        .join()
        .map_err(|_| anyhow!("git stdin writer thread panicked"))?;
    if output.status.success() {
        write_res?;
    }
    Ok(output)
}

/// Verifies that `worktree` has no modified tracked files and no non-ignored untracked
/// files (`git status --porcelain --untracked-files=all` is empty).
pub fn verify_clean_worktree(worktree: &Path) -> Result<()> {
    let status = git(
        worktree,
        &["status", "--porcelain", "--untracked-files=all"],
    )?;
    if !status.is_empty() {
        bail!(
            "clean worktree {} has uncommitted or untracked files:\n{status}",
            worktree.display()
        );
    }
    Ok(())
}

fn terminate_db_backends(admin: &mut postgres::Client, dbname: &str) -> Result<()> {
    validate_pg_ident(dbname, "database.database")?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let _ = admin.execute(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = $1 AND pid <> pg_backend_pid()",
            &[&dbname],
        )?;
        let active: i64 = admin
            .query_one(
                "SELECT count(*) FROM pg_stat_activity WHERE datname = $1 AND pid <> pg_backend_pid()",
                &[&dbname],
            )?
            .get(0);
        if active == 0 || Instant::now() >= deadline {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn ensure_unprivileged_role(admin: &mut postgres::Client, db: &DatabaseConfig) -> Result<()> {
    let Some(role) = &db.role else {
        return Ok(());
    };
    validate_pg_ident(&role.name, "database.role.name")?;
    let name = &role.name;
    let pw = escape_pg_literal(&role.password);
    let sql = format!(
        "DO $$ BEGIN
  IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = '{name}') THEN
    CREATE ROLE {name} LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS
      PASSWORD '{pw}';
  ELSE
    ALTER ROLE {name} LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS
      PASSWORD '{pw}';
  END IF;
END $$"
    );
    admin
        .batch_execute(&sql)
        .with_context(|| format!("failed to provision unprivileged Postgres role '{name}'"))
}

fn grant_role_on_database(db_admin: &mut postgres::Client, db: &DatabaseConfig) -> Result<()> {
    let Some(role) = &db.role else {
        return Ok(());
    };
    validate_pg_ident(&role.name, "database.role.name")?;
    validate_pg_ident(&db.schema, "database.schema")?;
    let name = &role.name;
    let schema = &db.schema;
    let sql = format!(
        "GRANT USAGE ON SCHEMA {schema} TO {name};
GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA {schema} TO {name};
GRANT USAGE, SELECT, UPDATE ON ALL SEQUENCES IN SCHEMA {schema} TO {name};
ALTER DEFAULT PRIVILEGES IN SCHEMA {schema}
  GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO {name};
ALTER DEFAULT PRIVILEGES IN SCHEMA {schema}
  GRANT USAGE, SELECT, UPDATE ON SEQUENCES TO {name};"
    );
    db_admin
        .batch_execute(&sql)
        .with_context(|| format!("failed to grant schema '{schema}' permissions to role '{name}'"))
}

pub(crate) fn run_command_with_timeout(
    mut cmd: Command,
    timeout: Option<Duration>,
) -> Result<Output> {
    let mut child = cmd.spawn()?;
    let mut stdout_pipe = child.stdout.take().expect("piped stdout");
    let mut stderr_pipe = child.stderr.take().expect("piped stderr");

    let stdout_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut buf);
        buf
    });
    let stderr_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut buf);
        buf
    });

    let status = match timeout {
        None => child.wait()?,
        Some(limit) => {
            let start = Instant::now();
            loop {
                if let Some(status) = child.try_wait()? {
                    break status;
                }
                if start.elapsed() >= limit {
                    let _ = child.kill();
                    let _ = child.wait();
                    // Detach reader threads rather than blocking on any surviving grandchild
                    // that inherited stdout/stderr descriptors.
                    drop(stdout_thread);
                    drop(stderr_thread);
                    bail!("hook timed out after {}s", limit.as_secs());
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    };

    let stdout = stdout_thread.join().unwrap_or_default();
    let stderr = stderr_thread.join().unwrap_or_default();
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

fn wait_for_port_open(port: u16, timeout: Duration) -> Result<()> {
    let start = Instant::now();
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    loop {
        if TcpStream::connect_timeout(&addr, Duration::from_millis(150)).is_ok() {
            return Ok(());
        }
        if start.elapsed() >= timeout {
            bail!(
                "service did not listen on 127.0.0.1:{port} within {}s",
                timeout.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn read_pid_file(path: &Path) -> Option<u32> {
    std::fs::read_to_string(path)
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()
}

#[cfg(unix)]
fn terminate_pid(pid: u32) {
    for sig in ["-TERM", "-KILL"] {
        let _ = Command::new("kill")
            .args([sig, &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let deadline = Instant::now() + Duration::from_secs(3);
        while is_pid_alive_unix(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        if !is_pid_alive_unix(pid) {
            return;
        }
    }
}

#[cfg(unix)]
fn is_pid_alive_unix(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(not(unix))]
fn terminate_pid(_pid: u32) {}

fn read_mutant_marker(path: &Path) -> Result<Option<MutantRecord>> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let record: MutantRecord = serde_json::from_str(&text)
        .with_context(|| format!("invalid mutant marker JSON at {}", path.display()))?;
    validate_mutant_lock_name(&record.lock_name)
        .with_context(|| format!("invalid mutant marker {}", path.display()))?;
    Ok(Some(record))
}

fn validate_mutant_lock_name(name: &str) -> Result<()> {
    if !(name.starts_with("mutant-")
        && name.ends_with(".lock")
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains(".."))
    {
        bail!("invalid mutant lock name '{name}'");
    }
    Ok(())
}

/// Generates 32 random bytes encoded as 64 lowercase hexadecimal characters.
pub fn random_hex_32() -> String {
    let mut bytes = [0u8; 32];
    #[cfg(unix)]
    {
        if File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut bytes))
            .is_ok()
        {
            return hex_encode(&bytes);
        }
    }
    // Cross-platform fallback mixing OS-seeded RandomState, high-res time, pid, and counter.
    let counter = RANDOM_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = now_nanos();
    let pid = std::process::id();
    let mut hasher = sha2::Sha256::new();
    for i in 0..4usize {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(counter);
        h.write_u128(nanos);
        h.write_u32(pid);
        h.write_usize(i);
        hasher.update(h.finish().to_le_bytes());
    }
    let digest = hasher.finalize();
    bytes.copy_from_slice(&digest);
    hex_encode(&bytes)
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn short_sha(sha: &str) -> &str {
    let end = sha.len().min(7);
    if sha.is_char_boundary(end) {
        &sha[..end]
    } else {
        sha
    }
}

/// Formats the current UTC instant as `YYYYMMDD-HHMMSS` using Howard Hinnant's
/// `civil_from_days` algorithm (zero external calendar dependencies).
pub fn utc_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let (days, rem) = ((secs / 86_400) as i64, secs % 86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}-{:02}{:02}{:02}",
        rem / 3_600,
        (rem % 3_600) / 60,
        rem % 60
    )
}

/// Exclusively creates a unique subdirectory under `base` named `name`, falling
/// back to `<name>-2`, `<name>-3`, ... when `AlreadyExists` occurs (Lesson U3).
///
/// Uses atomic `std::fs::create_dir` so concurrent runs within the same second
/// (even across separate OS processes) can never share or overwrite each other's
/// evidence directory.
pub fn create_unique_dir(base: &Path, name: &str) -> Result<PathBuf> {
    std::fs::create_dir_all(base)
        .with_context(|| format!("failed to create parent directory {}", base.display()))?;
    for k in 1usize.. {
        let candidate = if k == 1 {
            base.join(name)
        } else {
            base.join(format!("{name}-{k}"))
        };
        match std::fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("failed to create unique directory {}", candidate.display())
                });
            }
        }
    }
    unreachable!()
}

/// Best-effort attaches `replay.json`, `replay.html`, and `replay.md` to a
/// standalone [`RunResult`]. On failure, prints a warning to stderr and leaves
/// `result.replay` as `None` without altering the verdict or exit code.
pub(crate) fn attach_run_replay(
    spec: &ReproductionSpec,
    result: &mut RunResult,
    sha: Option<&str>,
) {
    let outcome_str = match result.outcome {
        runner::Outcome::Pass => "Pass",
        runner::Outcome::Fail => "Fail",
        runner::Outcome::Inconclusive => "Inconclusive",
    };
    let steps = crate::replay::relative_evidence_path(
        &result.steps_file,
        &result.evidence_dir,
        "steps.jsonl",
    )
    .filter(|_| result.steps_file.is_file());
    let formal = result.formal.as_ref().and_then(|f| {
        crate::replay::relative_evidence_path(&f.report_path, &result.evidence_dir, "formal.json")
            .filter(|_| f.report_path.is_file())
    });
    let exec = crate::replay::ReplayExecution {
        label: "run".to_string(),
        side: "run".to_string(),
        sha: sha.map(str::to_string),
        outcome: outcome_str.to_string(),
        summary: result.summary.clone(),
        duration_ms: u64::try_from(result.duration_ms).unwrap_or(u64::MAX),
        steps,
        formal,
    };
    let index = crate::replay::ReplayIndex::from_spec(
        crate::replay::ReplayCommand::Run,
        spec,
        outcome_str,
        Vec::new(),
        vec![exec],
    );
    if let Some(outputs) = crate::replay::try_write_replay_files(&result.evidence_dir, &index) {
        result.replay = Some(outputs.html_path);
    }
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

/// Converts `path` into a clean absolute [`PathBuf`]:
/// - When `path` already exists on disk, canonicalizes it (stripping Windows `\\?\`
///   verbatim prefixes so shell scripts and git worktrees receive standard paths).
/// - When `path` does not yet exist, joins it with `std::env::current_dir()` if
///   relative and lexically normalizes `.` and `..` components without touching disk.
pub fn absolutize_path(path: &Path) -> Result<PathBuf> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .context("failed to determine current working directory")?
            .join(path)
    };
    if let Ok(canonical) = std::fs::canonicalize(&abs) {
        return Ok(strip_windows_verbatim_prefix(canonical));
    }
    Ok(normalize_lexical(&abs))
}

fn strip_windows_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        if let Some(stripped) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(stripped);
        }
    }
    path
}

fn normalize_lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut stack: Vec<Component<'_>> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match stack.last() {
                Some(Component::Normal(_)) => {
                    stack.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => stack.push(comp),
            },
            other => stack.push(other),
        }
    }
    let mut out = PathBuf::new();
    for comp in stack {
        out.push(comp.as_os_str());
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

fn resolve_under(base: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn level2_config() -> ProjectConfig {
        ProjectConfig::parse_str(
            r#"
version: 2
repo: ./repo
workdir: .anabasis
services:
  public-api:
    port: 18080
    log_file: logs/public.log
    pid_file: pids/public.pid
  backoffice-api:
    port: 18081
    log_file: logs/backoffice.log
database:
  kind: postgres
  port: 55432
  database: app_verify
  template: app_clean
  admin_url: "host=127.0.0.1 port={{database.port}} user=postgres password=postgres dbname=postgres"
  role:
    name: app_repro
    password: qa-password
redis:
  port: 56379
  password: verify
  flush_on_reset: true
providers:
  port_base: 59993
  max_per_run: 6
slots:
  default: 3
  max: 8
  port_offset: { base: 2000, step: 100 }
  ports:
    kafka: 59092
    mock_gw: 59990
  env:
    SLOT_ID: "{{slot}}"
    COMMIT_SHA: "{{sha}}"
    ROOT_DIR: "{{worktree}}"
    WORK_DIR: "{{workdir}}"
    PUBLIC_PORT: "{{services.public-api.port}}"
    PG_PORT: "{{database.port}}"
    REDIS_PORT: "{{redis.port}}"
    KAFKA_PORT: "{{ports.kafka}}"
    ENC_KEY_A: "{{random_hex_32}}"
    ENC_KEY_B: "{{random_hex_32}}"
lifecycle:
  up: "echo up {{services}} {{env_file}}"
  down: "echo down"
"#,
        )
        .unwrap()
    }

    fn fake_sha(ch: char) -> String {
        ch.to_string().repeat(40)
    }

    /// Retries `try_lock_slot` briefly after a local `drop(lock)`: when sibling tests in the
    /// same process are between `fork` and `exec`, a child briefly inherits the fd until `exec`
    /// closes `O_CLOEXEC` descriptors.
    fn wait_lock_slot(wb: &Workbench, slot: u8) -> File {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(f) = wb.try_lock_slot(slot).unwrap() {
                return f;
            }
            assert!(
                Instant::now() < deadline,
                "slot {slot} lock did not release within 2s after drop"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait_reserve_slots(wb: &Workbench, shas: &[&str]) -> Vec<Arc<SlotReservation>> {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(rs) = wb.try_reserve_slots(shas).unwrap() {
                return rs;
            }
            assert!(
                Instant::now() < deadline,
                "slots did not become free within 2s after drop"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn init_git_repo(dir: &Path) -> (String, String) {
        std::fs::create_dir_all(dir).unwrap();
        git(dir, &["init", "-q"]).unwrap();
        std::fs::write(dir.join("app.txt"), "v1\n").unwrap();
        git(dir, &["add", "."]).unwrap();
        git(
            dir,
            &[
                "-c",
                "user.email=test@example.test",
                "-c",
                "user.name=test",
                "commit",
                "-q",
                "-m",
                "commit 1",
            ],
        )
        .unwrap();
        let sha1 = git(dir, &["rev-parse", "HEAD"]).unwrap();

        std::fs::write(dir.join("app.txt"), "v2\n").unwrap();
        git(dir, &["add", "."]).unwrap();
        git(
            dir,
            &[
                "-c",
                "user.email=test@example.test",
                "-c",
                "user.name=test",
                "commit",
                "-q",
                "-m",
                "commit 2",
            ],
        )
        .unwrap();
        let sha2 = git(dir, &["rev-parse", "HEAD"]).unwrap();
        (sha1, sha2)
    }

    fn test_workbench(dir: &Path, repo: Option<PathBuf>, slots: u8) -> Workbench {
        let cfg = level2_config();
        Workbench::from_config(
            cfg,
            dir.to_path_buf(),
            Some(dir.join(".anabasis")),
            repo,
            Some(slots),
        )
        .unwrap()
    }

    #[test]
    fn slot_context_computes_deterministic_ports_and_renders_env_templates() {
        let cfg = level2_config();
        let workdir = std::env::temp_dir().join("anabasis-test-wd");
        let worktree = std::env::temp_dir().join("anabasis-test-wt");
        let sha = fake_sha('a');

        let ctx0 = SlotContext::new(&cfg, 0, &sha, workdir.clone(), worktree.clone()).unwrap();
        assert_eq!(ctx0.offset, 0);
        assert_eq!(ctx0.service_ports["public-api"], 18080);
        assert_eq!(ctx0.service_ports["backoffice-api"], 18081);
        assert_eq!(ctx0.database_port, Some(55432));
        assert_eq!(ctx0.redis_port, Some(56379));
        assert_eq!(ctx0.provider_port_base, 59993);
        assert_eq!(ctx0.provider_port(2).unwrap(), 59995);
        assert_eq!(ctx0.aux_ports["kafka"], 59092);

        let ctx2 = SlotContext::new(&cfg, 2, &sha, workdir.clone(), worktree.clone()).unwrap();
        // offset = 2000 + 100 * 2 = 2200
        assert_eq!(ctx2.offset, 2200);
        assert_eq!(ctx2.service_ports["public-api"], 20280);
        assert_eq!(ctx2.service_ports["backoffice-api"], 20281);
        assert_eq!(ctx2.database_port, Some(57632));
        assert_eq!(ctx2.redis_port, Some(58579));
        assert_eq!(ctx2.provider_port_base, 62193);
        assert_eq!(ctx2.aux_ports["kafka"], 61292);

        let env = ctx2.render_slot_env(&cfg).unwrap();
        assert_eq!(env["SLOT_ID"], "2");
        assert_eq!(env["COMMIT_SHA"], sha);
        assert_eq!(env["ROOT_DIR"], worktree.display().to_string());
        assert_eq!(env["WORK_DIR"], workdir.display().to_string());
        assert_eq!(env["PUBLIC_PORT"], "20280");
        assert_eq!(env["PG_PORT"], "57632");
        assert_eq!(env["REDIS_PORT"], "58579");
        assert_eq!(env["KAFKA_PORT"], "61292");
        assert_eq!(env["ENC_KEY_A"].len(), 64);
        assert!(env["ENC_KEY_A"].chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(
            env["ENC_KEY_A"], env["ENC_KEY_B"],
            "same random_hex_32 must be shared within one render_slot_env call"
        );

        let admin = ctx2.database_admin_url(&cfg).unwrap().unwrap();
        assert!(admin.contains("port=57632"), "{admin}");
        let target_admin = ctx2
            .database_admin_url_for_db(&cfg, "app_verify")
            .unwrap()
            .unwrap();
        assert!(target_admin.contains("dbname=app_verify"), "{target_admin}");
        assert!(target_admin.contains("port=57632"), "{target_admin}");

        // Unknown placeholder fails, Go-template `{{.State}}` passes through untouched.
        let empty = BTreeMap::new();
        assert!(
            ctx2.render_template("{{ports.missing}}", "", &empty)
                .is_err()
        );
        assert_eq!(
            ctx2.render_template(
                "docker inspect --format '{{.State.Status}}' {{slot}}",
                "",
                &empty
            )
            .unwrap(),
            "docker inspect --format '{{.State.Status}}' 2"
        );
    }

    #[test]
    fn concurrent_slot_locking_prevents_double_allocation_and_reuses_released_slots() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let wb = test_workbench(&root, None, 2);
        let (a, b, c) = (fake_sha('a'), fake_sha('b'), fake_sha('c'));

        // Reserve slot 0 for SHA a.
        let r1 = wb.try_reserve_slots(&[&a]).unwrap().unwrap();
        assert_eq!(r1[0].instance.slot, 0);
        wb.write_slot_instance(&r1[0].instance).unwrap();

        // Reserve second slot for same SHA a -> gets slot 1 while slot 0 is locked.
        let r2 = wb.try_reserve_slots(&[&a]).unwrap().unwrap();
        assert_eq!(r2[0].instance.slot, 1);
        wb.write_slot_instance(&r2[0].instance).unwrap();

        // Both slots are locked -> third caller gets None (must wait).
        assert!(wb.try_reserve_slots(&[&b]).unwrap().is_none());
        assert!(wb.try_reserve_slots(&[&a]).unwrap().is_none());

        // More distinct SHAs than total slots -> immediate error, never waits.
        assert!(wb.try_reserve_slots(&[&a, &b, &c]).is_err());

        // Same SHA repeated shares one slot (fits in 1 free slot).
        drop(r2);
        let r3 = wait_reserve_slots(&wb, &[&a, &a]);
        assert_eq!(r3.len(), 2);
        assert_eq!(r3[0].instance.slot, 1);
        assert_eq!(r3[1].instance.slot, 1);

        // Concurrent thread cannot lock slot 0 or slot 1 while held here.
        let wb_clone = wb.clone();
        let blocked = std::thread::spawn(move || {
            (
                wb_clone.try_lock_slot(0).unwrap().is_none(),
                wb_clone.try_lock_slot(1).unwrap().is_none(),
            )
        })
        .join()
        .unwrap();
        assert_eq!(blocked, (true, true));

        drop(r1);
        drop(r3);
    }

    #[test]
    fn git_worktree_create_reuse_prune_after_delete_and_refuse_dirty() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let repo = root.join("repo");
        let (sha1, sha2) = init_git_repo(&repo);
        let wb = test_workbench(&root, Some(repo.clone()), 2);

        let wt = wb.clean_worktree_candidates(&sha1)[0].clone();
        assert!(wt.starts_with(wb.worktrees_dir()));

        // 1. Create clean worktree at sha1.
        wb.ensure_worktree(&sha1, &wt).unwrap();
        assert_eq!(git(&wt, &["rev-parse", "HEAD"]).unwrap(), sha1);
        assert_eq!(std::fs::read_to_string(wt.join("app.txt")).unwrap(), "v1\n");
        verify_clean_worktree(&wt).unwrap();

        // 2. Reuse existing worktree without error.
        wb.ensure_worktree(&sha1, &wt).unwrap();

        // 3. Refuse dirty worktree (tracked edit or untracked file).
        std::fs::write(wt.join("untracked.txt"), "dirty").unwrap();
        let dirty_err = verify_clean_worktree(&wt).unwrap_err().to_string();
        assert!(dirty_err.contains("untracked.txt"), "{dirty_err}");
        std::fs::remove_file(wt.join("untracked.txt")).unwrap();
        verify_clean_worktree(&wt).unwrap();

        // 4. Simulate interrupted worktree creation (missing `.git`, leftover junk) -> prune & recreate.
        std::fs::remove_file(wt.join(".git")).unwrap();
        std::fs::write(wt.join("junk"), "leftover").unwrap();
        wb.ensure_worktree(&sha1, &wt).unwrap();
        assert!(!wt.join("junk").exists());
        assert_eq!(git(&wt, &["rev-parse", "HEAD"]).unwrap(), sha1);

        // 5. Manually deleted worktree dir -> prune & recreate.
        std::fs::remove_dir_all(&wt).unwrap();
        wb.ensure_worktree(&sha1, &wt).unwrap();
        assert_eq!(git(&wt, &["rev-parse", "HEAD"]).unwrap(), sha1);

        // 6. Second SHA gets its own worktree path.
        let wt2 = wb.clean_worktree_candidates(&sha2)[0].clone();
        assert_ne!(wt, wt2);
        wb.ensure_worktree(&sha2, &wt2).unwrap();
        assert_eq!(
            std::fs::read_to_string(wt2.join("app.txt")).unwrap(),
            "v2\n"
        );
    }

    #[test]
    fn orphan_mutant_guard_drops_on_early_error_and_recovers_after_crash() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let down_log = root.join("down-invocations.txt");
        let down_cmd = format!(
            "node -e \"require('fs').appendFileSync('{}', 'down\\n')\"",
            down_log.display().to_string().replace('\\', "/")
        );
        let down_yaml = serde_json::to_string(&down_cmd).unwrap();

        let cfg = ProjectConfig::parse_str(&format!(
            r#"
version: 2
workdir: .anabasis
services:
  api: {{ port: 18080 }}
slots: {{ default: 2, max: 4 }}
lifecycle:
  up: "echo up"
  down: {down_yaml}
"#
        ))
        .unwrap();
        let wb = Workbench::from_config(
            cfg,
            root.clone(),
            Some(root.join(".anabasis")),
            None,
            Some(2),
        )
        .unwrap();

        let sha = fake_sha('a');
        let mutant_wt = wb.mutant_worktree_path(&sha, "0123456789ab");
        std::fs::create_dir_all(&mutant_wt).unwrap();
        let lock_name = Workbench::mutant_lock_name(&sha, "0123456789ab");

        // 1. Early error path: Drop runs `lifecycle.down` and removes the slot marker.
        let early_err = || -> Result<()> {
            let _guard = wb.register_mutant_on_slot(0, &mutant_wt, &sha, &lock_name)?;
            assert!(wb.mutant_marker_path(0)?.exists());
            bail!("simulated failure mid-run")
        };
        assert!(early_err().is_err());
        assert!(
            !wb.mutant_marker_path(0).unwrap().exists(),
            "Drop should remove mutant marker after teardown"
        );
        assert_eq!(
            std::fs::read_to_string(&down_log).unwrap().lines().count(),
            1
        );

        // 2. Crash without Drop (std::mem::forget): marker remains on slot 0.
        {
            let guard = wb
                .register_mutant_on_slot(0, &mutant_wt, &sha, &lock_name)
                .unwrap();
            std::mem::forget(guard);
        }
        assert!(wb.mutant_marker_path(0).unwrap().exists());

        // While another mutant process holds the mutant lock, slot 0 is treated as busy.
        let (mutant_lock, _) = wb.lock_mutant(&sha, "0123456789ab").unwrap();
        assert!(wb.try_lock_slot(0).unwrap().is_none());
        assert!(wb.mutant_marker_path(0).unwrap().exists());
        drop(mutant_lock);

        // Once the mutant lock is free, acquiring slot 0 automatically tears down remnants & clears marker.
        let slot_lock = wait_lock_slot(&wb, 0);
        assert!(!wb.mutant_marker_path(0).unwrap().exists());
        assert_eq!(
            std::fs::read_to_string(&down_log).unwrap().lines().count(),
            2
        );
        drop(slot_lock);
    }

    #[test]
    fn template_status_and_allow_create_false_refuses_to_recreate() {
        assert_eq!(
            TemplateStatus::from_comment(Some("abc"), "abc"),
            TemplateStatus::MatchesSha
        );
        assert_eq!(
            TemplateStatus::from_comment(None, "abc"),
            TemplateStatus::Missing
        );
        assert_eq!(
            TemplateStatus::from_comment(Some("def"), "abc"),
            TemplateStatus::DifferentSha("def".into())
        );
        assert_eq!(
            TemplateStatus::from_comment(Some(""), "abc"),
            TemplateStatus::DifferentSha(String::new())
        );

        // With allow_create = false and no running Postgres, ensure_template MUST refuse
        // without running teardown or up hooks (Lesson U4).
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let teardown_marker = root.join("teardown-ran");
        let teardown_cmd = format!(
            "node -e \"require('fs').writeFileSync('{}', 'boom')\"",
            teardown_marker.display().to_string().replace('\\', "/")
        );
        let teardown_yaml = serde_json::to_string(&teardown_cmd).unwrap();
        let cfg = ProjectConfig::parse_str(&format!(
            r#"
version: 2
workdir: .anabasis
services:
  api: {{ port: 18080 }}
database:
  kind: postgres
  port: 1
  database: app_verify
  template: app_clean
slots: {{ default: 1, max: 2 }}
lifecycle:
  up: "echo should-not-run"
  teardown: {teardown_yaml}
"#
        ))
        .unwrap();
        let wb = Workbench::from_config(cfg, root.clone(), None, None, Some(1)).unwrap();
        let ctx = SlotContext::new(
            &wb.config,
            0,
            fake_sha('b'),
            wb.workdir.clone(),
            root.clone(),
        )
        .unwrap();

        let err = wb
            .ensure_template(&ctx, &["api".to_string()], false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("allow_create = false"), "{err}");
        assert!(
            !teardown_marker.exists(),
            "allow_create = false must never run teardown/up"
        );
    }

    #[test]
    fn hook_enforces_precedence_timeout_and_redacts_secrets_in_errors() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let cfg = ProjectConfig::parse_str(
            r#"
version: 2
workdir: .anabasis
services:
  api: { port: 18080 }
env_guard:
  dead_proxy: http://127.0.0.1:9
  flag_prefix: VERIFY_
slots:
  default: 1
  max: 2
  env:
    SLOT_OVERRIDE: "from-slot-{{slot}}"
lifecycle:
  up: "echo ok"
"#,
        )
        .unwrap();
        let wb = Workbench::from_config(cfg, root.clone(), None, None, Some(1)).unwrap();
        let ctx = SlotContext::new(
            &wb.config,
            0,
            fake_sha('c'),
            wb.workdir.clone(),
            root.clone(),
        )
        .unwrap();

        // 1. Slot env and dead_proxy override conflicting reproduction env/flags.
        let print_hook = HookSpec::Command(
            "node -e \"console.log(JSON.stringify({slotVar:process.env.SLOT_OVERRIDE,proxy:process.env.HTTPS_PROXY,flag:process.env.VERIFY_OK}))\"".into(),
        );
        let flags = BTreeMap::from([("VERIFY_OK".into(), "true".into())]);
        let extra = BTreeMap::from([("SLOT_OVERRIDE".into(), "from-repro".into())]);
        let out = wb
            .run_hook(
                "check",
                &print_hook,
                &ctx,
                &flags,
                &extra,
                &BTreeMap::new(),
                &[],
            )
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["slotVar"], "from-slot-0");
        assert_eq!(parsed["proxy"], "http://127.0.0.1:9");
        assert_eq!(parsed["flag"], "true");

        // 2. Failing hook output scrubs JWTs and runtime secrets.
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.signature";
        let fail_hook = HookSpec::Command(format!(
            "node -e \"console.error('leaked {jwt} and super-secret-999'); process.exit(1)\""
        ));
        let err = wb
            .run_hook(
                "fail",
                &fail_hook,
                &ctx,
                &BTreeMap::new(),
                &BTreeMap::new(),
                &BTreeMap::new(),
                &["super-secret-999".to_string()],
            )
            .unwrap_err()
            .to_string();
        assert!(!err.contains(jwt), "JWT leaked in hook error: {err}");
        assert!(!err.contains("super-secret-999"), "secret leaked: {err}");
        assert!(err.contains("<redacted-jwt>"), "{err}");
        assert!(err.contains("<redacted>"), "{err}");

        // 3. Timeout kills slow hook.
        let slow_hook = HookSpec::Detailed(crate::config::HookDetail {
            command: "node -e \"setTimeout(() => {}, 15000)\"".into(),
            cwd: None,
            timeout_s: Some(1),
            env: BTreeMap::new(),
        });
        let err = wb
            .run_hook(
                "slow",
                &slow_hook,
                &ctx,
                &BTreeMap::new(),
                &BTreeMap::new(),
                &BTreeMap::new(),
                &[],
            )
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("timed out"),
            "expected timeout error, got: {err:#}"
        );
    }

    #[test]
    fn prepare_mutant_worktree_applies_patch_and_leaves_clean_worktree_intact() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let repo = root.join("repo");
        let (sha1, _) = init_git_repo(&repo);
        let wb = test_workbench(&root, Some(repo), 2);

        let clean_wt = wb.clean_worktree_candidates(&sha1)[0].clone();
        wb.ensure_worktree(&sha1, &clean_wt).unwrap();

        let patch = concat!(
            "diff --git a/app.txt b/app.txt\n",
            "--- a/app.txt\n",
            "+++ b/app.txt\n",
            "@@ -1 +1 @@\n",
            "-v1\n",
            "+mutated\n",
        );
        let mutant_wt = wb
            .prepare_mutant_worktree(&sha1, "deadbeef1234", patch.as_bytes(), &["app.txt".into()])
            .unwrap();
        assert!(mutant_wt.starts_with(wb.mutants_dir()));
        assert_eq!(
            std::fs::read_to_string(mutant_wt.join("app.txt")).unwrap(),
            "mutated\n"
        );
        assert_eq!(
            std::fs::read_to_string(clean_wt.join("app.txt")).unwrap(),
            "v1\n"
        );
        verify_clean_worktree(&clean_wt).unwrap();

        // Re-applying on the same mutant worktree resets cleanly and does not double-apply.
        wb.prepare_mutant_worktree(&sha1, "deadbeef1234", patch.as_bytes(), &["app.txt".into()])
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(mutant_wt.join("app.txt")).unwrap(),
            "mutated\n"
        );

        // Wrong declared file list is rejected.
        assert!(
            wb.prepare_mutant_worktree(
                &sha1,
                "deadbeef1234",
                patch.as_bytes(),
                &["other.txt".into()],
            )
            .is_err()
        );
    }

    #[test]
    fn down_slots_tears_down_idle_slots_and_skips_locked_slots() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let teardown_log = root.join("teardown.log");
        let teardown_cmd = format!(
            "node -e \"require('fs').appendFileSync('{}', 'slot=' + process.env.ANABASIS_SLOT + '\\n')\"",
            teardown_log.display().to_string().replace('\\', "/")
        );
        let teardown_yaml = serde_json::to_string(&teardown_cmd).unwrap();
        let cfg = ProjectConfig::parse_str(&format!(
            r#"
version: 2
workdir: .anabasis
services:
  api: {{ port: 18080 }}
slots: {{ default: 2, max: 4 }}
lifecycle:
  up: "echo up"
  down: "echo down"
  teardown: {teardown_yaml}
"#
        ))
        .unwrap();
        let wb = Workbench::from_config(cfg, root.clone(), None, None, Some(2)).unwrap();

        let (a, b) = (fake_sha('a'), fake_sha('b'));
        let r0 = wb.try_reserve_slots(&[&a]).unwrap().unwrap();
        wb.write_slot_instance(&r0[0].instance).unwrap();
        let r1 = wb.try_reserve_slots(&[&b]).unwrap().unwrap();
        wb.write_slot_instance(&r1[0].instance).unwrap();

        // Keep slot 0 locked; release slot 1 and wait until OS lock is observable as free.
        drop(r1);
        drop(wait_lock_slot(&wb, 1));

        let lines = wb.down_slots(None).unwrap();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[0].contains("slot 0") && lines[0].contains("in use"),
            "{lines:?}"
        );
        assert!(
            lines[1].contains("slot 1") && lines[1].contains("torn down"),
            "{lines:?}"
        );

        let logged = std::fs::read_to_string(&teardown_log).unwrap();
        assert_eq!(logged.trim(), "slot=1");
        assert_eq!(wb.list_slot_instances().unwrap().len(), 1);

        // Release slot 0 and tear down specifically `--slot 0`.
        drop(r0);
        drop(wait_lock_slot(&wb, 0));
        let lines = wb.down_slots(Some(0)).unwrap();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("slot 0") && lines[0].contains("torn down"));
        assert!(wb.list_slot_instances().unwrap().is_empty());
    }

    #[test]
    fn absolutizes_workdir_and_worktree_in_level1_and_level2() {
        // Level 1 with relative config_dir (`.`) and relative workdir (`.anabasis`)
        let l1_cfg = ProjectConfig::parse_str(
            r#"
version: 2
workdir: ./.anabasis-l1-test
services:
  api:
    url: http://127.0.0.1:3000
"#,
        )
        .unwrap();
        let l1_wb =
            Workbench::from_config(l1_cfg.clone(), PathBuf::from("."), None, None, None).unwrap();
        assert!(l1_wb.config_dir.is_absolute(), "{:?}", l1_wb.config_dir);
        assert!(l1_wb.workdir.is_absolute(), "{:?}", l1_wb.workdir);
        assert_ne!(l1_wb.config_dir, Path::new("."));

        let l1_ctx = SlotContext::new(
            &l1_cfg,
            0,
            "",
            PathBuf::from("./.anabasis-l1-test"),
            PathBuf::from("."),
        )
        .unwrap();
        let empty = BTreeMap::new();
        let l1_wd = l1_ctx.render_template("{{workdir}}", "", &empty).unwrap();
        let l1_wt = l1_ctx.render_template("{{worktree}}", "", &empty).unwrap();
        assert!(Path::new(&l1_wd).is_absolute(), "L1 workdir={l1_wd}");
        assert!(Path::new(&l1_wt).is_absolute(), "L1 worktree={l1_wt}");
        assert_ne!(l1_wt, ".");
        assert!(!l1_wd.starts_with("./"), "L1 workdir={l1_wd}");

        // Level 2 with relative config_dir, workdir, repo, and not-yet-created worktree path
        let l2_cfg = ProjectConfig::parse_str(
            r#"
version: 2
repo: .
workdir: ./.anabasis-l2-test
services:
  api:
    port: 18080
slots:
  default: 1
  max: 2
  env:
    ROOT_PATH: "{{worktree}}"
    WORK_PATH: "{{workdir}}"
lifecycle:
  up: "echo up"
"#,
        )
        .unwrap();
        let l2_wb = Workbench::from_config(
            l2_cfg.clone(),
            PathBuf::from("."),
            Some(PathBuf::from("./.anabasis-override")),
            Some(PathBuf::from(".")),
            Some(1),
        )
        .unwrap();
        assert!(l2_wb.config_dir.is_absolute());
        assert!(l2_wb.workdir.is_absolute());
        assert!(l2_wb.repo.as_ref().unwrap().is_absolute());
        assert!(!l2_wb.workdir.to_string_lossy().contains("/./"));

        let l2_ctx = SlotContext::new(
            &l2_cfg,
            0,
            fake_sha('d'),
            PathBuf::from("./.anabasis-override"),
            PathBuf::from("./.anabasis-override/worktrees/ddddddd"),
        )
        .unwrap();
        let rendered = l2_ctx.render_slot_env(&l2_cfg).unwrap();
        assert!(
            Path::new(&rendered["WORK_PATH"]).is_absolute(),
            "L2 workdir={}",
            rendered["WORK_PATH"]
        );
        assert!(
            Path::new(&rendered["ROOT_PATH"]).is_absolute(),
            "L2 worktree={}",
            rendered["ROOT_PATH"]
        );
        assert!(
            !rendered["ROOT_PATH"].starts_with("./"),
            "L2 worktree={}",
            rendered["ROOT_PATH"]
        );
    }

    #[test]
    fn prepare_hook_omits_dead_proxy_while_build_and_up_enforce_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let cfg = ProjectConfig::parse_str(
            r#"
version: 2
services:
  api:
    port: 18080
env_guard:
  dead_proxy: http://127.0.0.1:9
lifecycle:
  up: "echo up"
"#,
        )
        .unwrap();
        let wb = Workbench::from_config(cfg, root.clone(), None, None, Some(1)).unwrap();
        let ctx = SlotContext::new(&wb.config, 0, fake_sha('e'), wb.workdir.clone(), root).unwrap();

        #[cfg(unix)]
        let print_proxy = HookSpec::Command(
            "printf 'HTTP=%s|HTTPS=%s' \"${HTTP_PROXY:-}\" \"${HTTPS_PROXY:-}\"".to_string(),
        );
        #[cfg(windows)]
        let print_proxy =
            HookSpec::Command("echo HTTP=%HTTP_PROXY%^|HTTPS=%HTTPS_PROXY%".to_string());

        let prep_out = wb
            .run_hook(
                "prepare",
                &print_proxy,
                &ctx,
                &BTreeMap::new(),
                &BTreeMap::new(),
                &BTreeMap::new(),
                &[],
            )
            .unwrap();
        assert!(
            !prep_out.contains("http://127.0.0.1:9"),
            "lifecycle.prepare must not receive dead_proxy: {prep_out}"
        );

        for hook_name in ["build", "up", "reset"] {
            let out = wb
                .run_hook(
                    hook_name,
                    &print_proxy,
                    &ctx,
                    &BTreeMap::new(),
                    &BTreeMap::new(),
                    &BTreeMap::new(),
                    &[],
                )
                .unwrap();
            assert!(
                out.contains("HTTP=http://127.0.0.1:9") && out.contains("HTTPS=http://127.0.0.1:9"),
                "lifecycle.{hook_name} must enforce dead_proxy: {out}"
            );
        }
    }
}
