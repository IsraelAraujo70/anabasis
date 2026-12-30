//! Which services a run needs and where they answer: the addresses of the services, the database
//! and Redis, as `anabasis.yaml` says them.

use std::collections::BTreeSet;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};

use crate::config::{
    DatabaseConfig, DatabaseKind, EnvGuardConfig, PersonaAuth, ProjectConfig, RedisConfig,
    ServiceConfig,
};
use crate::env_guard;
use crate::lifecycle::postgres_dsn;
use crate::mysql_db;
use crate::redis::RedisEndpoint;
use crate::spec::{FormalProbe, ReproductionSpec, Step};

/// The services a run needs: those the spec names, else those its steps talk to, else all.
pub fn infer_required_services(spec: &ReproductionSpec, config: &ProjectConfig) -> Vec<String> {
    if !spec.requires.services.is_empty() {
        return spec.requires.services.clone();
    }
    fn collect_persona(persona_name: &str, config: &ProjectConfig, set: &mut BTreeSet<String>) {
        if let Some(p) = config.personas.get(persona_name) {
            if let Some(svc) = &p.service {
                set.insert(svc.clone());
            }
            if let PersonaAuth::HttpLogin {
                service: Some(svc), ..
            } = &p.auth
            {
                set.insert(svc.clone());
            }
        }
    }
    fn collect_step(step: &Step, config: &ProjectConfig, set: &mut BTreeSet<String>) {
        match step {
            Step::Http(h) => {
                if let Some(svc) = &h.service {
                    set.insert(svc.clone());
                }
                if let Some(p) = &h.persona {
                    collect_persona(p, config, set);
                }
            }
            Step::HttpConcurrent(s) => {
                for r in &s.requests {
                    if let Some(svc) = &r.service {
                        set.insert(svc.clone());
                    }
                    if let Some(p) = &r.persona {
                        collect_persona(p, config, set);
                    }
                }
            }
            Step::Send(s) => {
                set.extend(s.requests().filter_map(|r| r.service.clone()));
                for p in s.requests().filter_map(|r| r.persona.as_ref()) {
                    collect_persona(p, config, set);
                }
            }
            Step::Log(l) => {
                set.insert(l.service.clone());
            }
            Step::Chaos(c) => {
                let mut svcs = Vec::new();
                if let Some(f) = &c.fault {
                    f.collect_callback_services(&mut svcs);
                }
                if let Some(cb) = &c.callback {
                    svcs.push(cb.service.clone());
                }
                for cb in &c.callbacks {
                    svcs.push(cb.service.clone());
                }
                for s in svcs {
                    set.insert(s);
                }
            }
            Step::Clock(_) => {
                if let Some(clock) = &config.clock
                    && let Some(svc) = &clock.service
                {
                    set.insert(svc.clone());
                }
            }
            Step::WaitUntil(w) => collect_step(&w.step, config, set),
            _ => {}
        }
    }

    let mut set = BTreeSet::new();
    for step in &spec.steps {
        collect_step(step, config, &mut set);
    }
    if let Some(formal) = &spec.formal {
        for probe in formal.probes.values() {
            if let FormalProbe::Http {
                service, persona, ..
            } = probe
            {
                set.insert(service.clone());
                if let Some(p) = persona {
                    collect_persona(p, config, &mut set);
                }
            }
        }
    }
    if set.is_empty() {
        config.services.keys().cloned().collect()
    } else {
        set.into_iter().collect()
    }
}

pub fn resolve_service_url(name: &str, svc: &ServiceConfig) -> Result<String> {
    if let Some(url) = &svc.url {
        return Ok(url.trim_end_matches('/').to_string());
    }
    if let Some(port) = svc.port {
        return Ok(format!("http://127.0.0.1:{port}"));
    }
    bail!("service '{name}' has neither url nor port configured")
}

pub fn resolve_database_url(db: &DatabaseConfig, guard: &EnvGuardConfig) -> Result<String> {
    if let Some(url) = &db.url {
        // Nothing fills in a template here, so what is used is what is written.
        if db.kind == DatabaseKind::Postgres {
            env_guard::validate_postgres_url(url, guard).context("database.url")?;
        }
        return Ok(url.clone());
    }
    let port = db
        .port
        .ok_or_else(|| anyhow::anyhow!("database requires url or port"))?;
    if db.kind == DatabaseKind::Mysql {
        return mysql_db::url_of(db, port);
    }
    postgres_dsn(db, port)
}

/// Resolves a [`RedisConfig`] into a loopback [`RedisEndpoint`].
pub fn resolve_redis_endpoint(cfg: &RedisConfig) -> Result<RedisEndpoint> {
    if let Some(url) = &cfg.url {
        let rest = url
            .strip_prefix("redis://")
            .ok_or_else(|| anyhow::anyhow!("redis.url must use redis:// scheme"))?;
        let before_path = rest.split(['/', '?', '#']).next().unwrap_or("");
        let (password, authority) = match before_path.rsplit_once('@') {
            Some((userinfo, host_port)) => {
                let pw = userinfo
                    .split_once(':')
                    .map(|(_, p)| p)
                    .unwrap_or(userinfo)
                    .to_string();
                (Some(pw).filter(|s| !s.is_empty()), host_port)
            }
            None => (cfg.password.clone(), before_path),
        };
        let (host, port) = parse_host_port(authority, 6379)?;
        return RedisEndpoint::new(host, port, password);
    }
    let port = cfg
        .port
        .ok_or_else(|| anyhow::anyhow!("redis requires url or port"))?;
    RedisEndpoint::new(&cfg.host, port, cfg.password.clone())
}

pub fn parse_host_port(authority: &str, default_port: u16) -> Result<(&str, u16)> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, after) = rest
            .split_once(']')
            .ok_or_else(|| anyhow::anyhow!("malformed IPv6 authority '{authority}'"))?;
        let port = match after.strip_prefix(':') {
            Some(p) => p
                .parse::<u16>()
                .with_context(|| format!("invalid port '{p}' in '{authority}'"))?,
            None if after.is_empty() => default_port,
            None => bail!("malformed authority '{authority}'"),
        };
        return Ok((host, port));
    }
    match authority.split_once(':') {
        Some((host, p)) => {
            let port = p
                .parse::<u16>()
                .with_context(|| format!("invalid port '{p}' in '{authority}'"))?;
            Ok((host, port))
        }
        None => Ok((authority, default_port)),
    }
}

pub fn parse_url_port(url: &str) -> Option<u16> {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))?;
    let authority = rest.split('/').next()?;
    let default = if url.starts_with("https://") { 443 } else { 80 };
    parse_host_port(authority, default).ok().map(|(_, p)| p)
}

/// Resolved target endpoint and metadata for one service.
#[derive(Debug, Clone)]
pub struct ResolvedService {
    pub name: String,
    pub base_url: String,
    pub log_file: Option<PathBuf>,
    pub pid_file: Option<PathBuf>,
    pub pid: Option<u32>,
}

impl ResolvedService {
    /// Its process: the one started here, or the one in its `pid_file`.
    pub fn known_pid(&self) -> Option<u32> {
        let written = || {
            std::fs::read_to_string(self.pid_file.as_ref()?)
                .ok()?
                .trim()
                .parse()
                .ok()
        };
        self.pid.or_else(written)
    }
}
