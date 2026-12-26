use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};

use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;

use crate::aws::ResolvedAwsConfig;
use crate::config::{DatabaseKind, ProjectConfig};
use crate::containers;
use crate::env_guard;
use crate::interleave::{self, PgProxy};
use crate::mysql_db;
use crate::redis::RedisEndpoint;
use crate::runner;

use super::database::{override_pg_dbname, postgres_dsn};
use super::util::{absolutize_path, random_hex_32, resolve_under, short_sha};

static TEMPLATE_TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\{\{([^{}]+)\}\}").unwrap());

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
    /// `{{random_hex_32}}`: the hooks and the services of a run get the same one.
    random_hex: String,
    pub workdir: PathBuf,
    pub worktree: PathBuf,
    pub offset: u16,
    pub service_ports: BTreeMap<String, u16>,
    pub service_urls: BTreeMap<String, String>,
    pub container_ports: BTreeMap<String, u16>,
    pub container_extra_ports: BTreeMap<String, BTreeMap<String, u16>>,
    pub database_port: Option<u16>,
    /// The port of the proxy of `interleave`, for the services of a run whose order it controls, and
    /// of the database in every other one.
    pub interleave_port: Option<u16>,
    pub redis_port: Option<u16>,
    pub provider_port_base: u16,
    pub aux_ports: BTreeMap<String, u16>,
}

/// What a step or a probe that takes the names of the run may name, besides those with a `.`, which
/// come from `anabasis.yaml`. [`SlotContext::runtime_templates`] gives their values.
const RUN_NAMES: &[&str] = &[
    "slot",
    "run_id",
    "random_uuid",
    "workdir",
    "worktree",
    "sha",
    "sha7",
];

/// Those with a `.`, as [`SlotContext::runtime_templates`] writes them.
static RUN_NAME_OF_CONFIG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:database\.port|redis\.port|aws\.(?:endpoint|region|table_prefix)|ports\.[^.]+|services\.[^.]+\.(?:port|url)|containers\.[^.]+\.(?:port|url|ports\.[^.]+))$",
    )
    .unwrap()
});

/// Whether `{{name}}` is one that anabasis itself knows, and no step has to save.
pub(crate) fn is_run_name(name: &str) -> bool {
    RUN_NAMES.contains(&name) || RUN_NAME_OF_CONFIG.is_match(name)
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
            random_hex: random_hex_32(),
            workdir,
            worktree,
            offset,
            service_ports,
            service_urls,
            container_ports,
            container_extra_ports,
            database_port,
            interleave_port: database_port.or_else(|| interleave::port_of(None, config)),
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

    /// Returns a clone of this [`SlotContext`] with a fresh `run_id`, `random_uuid` and
    /// `random_hex_32`, while preserving the slot number, SHA, workdir, worktree, and shifted ports.
    pub fn fresh_run(&self) -> Self {
        let mut next = self.clone();
        next.random_uuid = containers::random_uuid_v4();
        next.random_hex = random_hex_32();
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
    /// - `{{database.port}}`, `{{interleave.port}}`, `{{redis.port}}`, `{{random_hex_32}}`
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

    /// The same, for services that the proxy of `interleave` stands before.
    pub(super) fn behind(&self, proxy: Option<&Arc<PgProxy>>) -> Self {
        Self {
            interleave_port: proxy.map(|p| p.port()).or(self.interleave_port),
            ..self.clone()
        }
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
            "interleave.port" => self
                .interleave_port
                .map(|p| p.to_string())
                .ok_or_else(|| anyhow!("template '{{{{interleave.port}}}}' requires database")),
            "redis.port" => self
                .redis_port
                .map(|p| p.to_string())
                .ok_or_else(|| anyhow!("template '{{{{redis.port}}}}' requires redis.port")),
            "random_hex_32" => {
                if random_hex.is_empty() {
                    Ok(self.random_hex.clone())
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
        let names = RUN_NAMES
            .iter()
            .filter(|n| !n.starts_with("sha") || !self.sha.is_empty());
        map.extend(names.filter_map(|n| Some((n.to_string(), self.resolve_token(n, "").ok()?))));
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
    /// shared by the whole run, so that sibling services share keys.
    pub fn render_slot_env(&self, config: &ProjectConfig) -> Result<BTreeMap<String, String>> {
        let Some(slots_cfg) = &config.slots else {
            return Ok(BTreeMap::new());
        };
        let empty = BTreeMap::new();
        let mut out = BTreeMap::new();
        for (k, v) in &slots_cfg.env {
            let rendered = self
                .render_template(v, "", &empty)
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
            match db.kind {
                DatabaseKind::Mysql => env_guard::validate_dsn_url(&rendered, &config.env_guard),
                DatabaseKind::Postgres => {
                    env_guard::validate_postgres_url(&rendered, &config.env_guard)
                }
            }
            .context("database.url")?;
            return Ok(Some(rendered));
        }
        let port = self
            .database_port
            .ok_or_else(|| anyhow!("database requires url or port"))?;
        if db.kind == DatabaseKind::Mysql {
            return mysql_db::url_of(db, port).map(Some);
        }
        postgres_dsn(db, port).map(Some)
    }

    /// Resolves the admin connection URL/DSN for template & database DDL.
    pub fn database_admin_url(&self, config: &ProjectConfig) -> Result<Option<String>> {
        let Some(db) = &config.database else {
            return Ok(None);
        };
        let empty = BTreeMap::new();
        if let Some(admin_url) = &db.admin_url {
            let rendered = self.render_template(admin_url, "", &empty)?;
            match db.kind {
                DatabaseKind::Mysql => env_guard::validate_dsn_url(&rendered, &config.env_guard),
                DatabaseKind::Postgres => {
                    env_guard::validate_postgres_dsn(&rendered, &config.env_guard)
                }
            }
            .context("database.admin_url")?;
            return Ok(Some(rendered));
        }
        if db.kind == DatabaseKind::Mysql {
            return Ok(None);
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
        let address = override_pg_dbname(&base, dbname);
        // Looked at again: what was cut out of the text may have been a piece of a password.
        if (config.database.as_ref()).is_some_and(|db| db.kind == DatabaseKind::Postgres) {
            env_guard::validate_postgres_dsn(&address, &config.env_guard)
                .with_context(|| format!("database.admin_url, with '{dbname}' as the database"))?;
        }
        Ok(Some(address))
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
