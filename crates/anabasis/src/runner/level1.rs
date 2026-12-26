use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::aws::ResolvedAwsConfig;
use crate::cause::{Cause, PhaseTimings, millis};
use crate::chaos::{self, RunningChaosProviders};
use crate::config::{
    DatabaseConfig, DatabaseKind, PersonaAuth, ProjectConfig, RedisConfig, ServiceConfig,
};
use crate::containers::RunningContainers;
use crate::env_guard;
use crate::interleave::{self, PgProxy};
use crate::lifecycle::SlotContext;
use crate::mysql_db;
use crate::provider::{self, RunningProviders};
use crate::redact::{self, EvidenceWriter};
use crate::redis::RedisEndpoint;
use crate::spec::{FormalProbe, ReproductionSpec, Role, Step};

use super::{
    EvidenceLine, Outcome, ResolvedService, RunResult, RunTarget, append_forged_ip_notice, execute,
    write_evidence,
};

// -----------------------------------------------------------------------------
// Level 1 Plug-and-Play Lifecycle (`anabasis run`)
// -----------------------------------------------------------------------------

struct ManagedServiceHandle {
    child: Child,
    stop_cmd: Option<String>,
    cwd: PathBuf,
    pid_file: Option<PathBuf>,
}

struct ManagedServices {
    handles: Vec<ManagedServiceHandle>,
}

impl Drop for ManagedServices {
    fn drop(&mut self) {
        for handle in self.handles.iter_mut().rev() {
            if let Some(stop_cmd) = &handle.stop_cmd {
                let _ = run_shell_command(stop_cmd, &handle.cwd, &BTreeMap::new());
            }
            let _ = handle.child.kill();
            let _ = handle.child.wait();
            if let Some(pid_file) = &handle.pid_file {
                let _ = std::fs::remove_file(pid_file);
            }
        }
    }
}

/// Executes a full Level 1 run:
/// 1. Resolves required services, Redis endpoint, and Postgres DSN.
/// 2. Starts fake providers (`RunningProviders` RAII guard).
/// 3. Starts any managed services (`ServiceConfig.start` + healthcheck/port wait, `ManagedServices` RAII guard).
/// 4. Optionally flushes Redis (`flush_on_reset`) and runs `ProjectConfig.reset`.
/// 5. Calls [`execute`] and tears down managed services & fake providers automatically.
pub fn run_level1(
    spec: &ReproductionSpec,
    config: &ProjectConfig,
    config_dir: &Path,
    out_dir: Option<&Path>,
    skip_formal: bool,
) -> Result<RunResult> {
    run_level1_with_spec_dir(spec, config, config_dir, None, out_dir, skip_formal)
}

/// Like [`run_level1`], also passing the spec YAML directory for `formal:` search roots.
pub fn run_level1_with_spec_dir(
    spec: &ReproductionSpec,
    config: &ProjectConfig,
    config_dir: &Path,
    spec_dir: Option<&Path>,
    out_dir: Option<&Path>,
    skip_formal: bool,
) -> Result<RunResult> {
    let abs_config_dir = crate::lifecycle::absolutize_path(config_dir)?;
    let workdir =
        crate::lifecycle::absolutize_path(&resolve_under(&abs_config_dir, &config.workdir))?;
    run_level1_full(
        spec,
        config,
        &abs_config_dir,
        &workdir,
        spec_dir,
        out_dir,
        skip_formal,
        None,
    )
}

/// Full Level 1 entrypoint accepting an explicit workdir and optional suite-scoped
/// containers to reuse across specs.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_level1_full(
    spec: &ReproductionSpec,
    config: &ProjectConfig,
    config_dir: &Path,
    workdir: &Path,
    spec_dir: Option<&Path>,
    out_dir: Option<&Path>,
    skip_formal: bool,
    reused_containers: Option<&RunningContainers>,
) -> Result<RunResult> {
    let started = Instant::now();
    let config_dir_buf = crate::lifecycle::absolutize_path(config_dir)?;
    let config_dir = config_dir_buf.as_path();
    let workdir = crate::lifecycle::absolutize_path(workdir)?;

    let evidence_dir = match out_dir {
        Some(dir) => {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("failed to create evidence dir {}", dir.display()))?;
            dir.to_path_buf()
        }
        None => crate::lifecycle::create_unique_dir(
            &workdir.join("evidence"),
            &format!("run-{}-{}", crate::lifecycle::utc_timestamp(), spec.id),
        )?,
    };

    let required_services = infer_required_services(spec, config);
    let slot_ctx = SlotContext::new(config, 0, "", workdir.clone(), config_dir.to_path_buf())?;

    // 0. Start managed isolated containers / compose (if configured), reusing any
    // suite-scoped containers owned by the caller's worker.
    let running_containers =
        match RunningContainers::start_for_run(config, &slot_ctx, config_dir, reused_containers) {
            Ok(c) => c,
            Err(e) => {
                return Ok(early_inconclusive(
                    spec,
                    &evidence_dir,
                    format!("containers startup: {e:#}"),
                ));
            }
        };

    let resolved_aws = match &config.aws {
        Some(aws_cfg) => match ResolvedAwsConfig::resolve(aws_cfg, &slot_ctx, &config.env_guard) {
            Ok(resolved) => Some(resolved),
            Err(e) => {
                return Ok(early_inconclusive(
                    spec,
                    &evidence_dir,
                    format!("aws config: {e:#}"),
                ));
            }
        },
        None => None,
    };
    let runtime_templates = slot_ctx.runtime_templates(resolved_aws.as_ref());

    let database_url = config
        .database
        .as_ref()
        .map(resolve_database_url)
        .transpose()?;
    let redis_endpoint = config
        .redis
        .as_ref()
        .map(resolve_redis_endpoint)
        .transpose()?;

    // 1. Start fake providers and built-in chaos providers (before services so env_vars inject).
    let pids_dir = workdir.join("pids/providers");
    let running_providers: Option<RunningProviders> = if spec.requires.providers.is_empty() {
        None
    } else {
        match provider::start_providers(
            &spec.requires.providers,
            &config.providers,
            &config.env_guard,
            config.providers.port_base,
            &[config_dir],
            &pids_dir,
            &evidence_dir,
        ) {
            Ok(p) => Some(p),
            Err(e) => {
                return Ok(early_inconclusive(
                    spec,
                    &evidence_dir,
                    format!("providers: {e:#}"),
                ));
            }
        }
    };

    let stand_ins = &spec.requires.stand_ins;
    let ports = (config.providers.port_base, spec.requires.providers.len());
    let running_stand_ins = match crate::stand_in::Running::start(stand_ins, ports, &evidence_dir) {
        Ok(running) => running,
        Err(e) => {
            let reason = format!("stand-ins: {e:#}");
            return Ok(early_inconclusive(spec, &evidence_dir, reason));
        }
    };

    let merged_chaos =
        chaos::merge_chaos_configs(&config.chaos_providers, &spec.requires.chaos_providers);
    let running_chaos: Option<RunningChaosProviders> = if merged_chaos.is_empty() {
        None
    } else {
        match chaos::start_chaos_providers(
            &merged_chaos,
            &config.env_guard,
            Ok,
            Some(&evidence_dir),
        ) {
            Ok(c) => Some(c),
            Err(e) => {
                return Ok(early_inconclusive(
                    spec,
                    &evidence_dir,
                    format!("chaos providers: {e:#}"),
                ));
            }
        }
    };

    let mut provider_env = running_providers
        .as_ref()
        .map(RunningProviders::env_vars)
        .unwrap_or_default();
    if let Some(chaos) = &running_chaos {
        provider_env.extend(chaos.env_vars());
    }
    provider_env.extend(running_stand_ins.env_vars());
    let provider_records = running_providers
        .as_ref()
        .map(|p| p.records.clone())
        .unwrap_or_default();

    let pg_proxy = match interleave::start(spec, database_url.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let result = early_inconclusive(spec, &evidence_dir, format!("interleave: {e:#}"));
            return Ok(interleave::blame_spec(result));
        }
    };

    // 2. Start managed services (or verify already-running services).
    let mut managed = ManagedServices {
        handles: Vec::new(),
    };
    let mut resolved_services = BTreeMap::new();

    for svc_name in &required_services {
        let Some(svc_cfg) = config.services.get(svc_name) else {
            return Ok(early_inconclusive(
                spec,
                &evidence_dir,
                format!("unknown service '{svc_name}'"),
            ));
        };
        let base_url = match resolve_service_url(svc_name, svc_cfg) {
            Ok(u) => u,
            Err(e) => {
                return Ok(early_inconclusive(
                    spec,
                    &evidence_dir,
                    format!("service '{svc_name}': {e:#}"),
                ));
            }
        };
        let log_file = svc_cfg
            .log_file
            .as_deref()
            .map(|p| resolve_under(config_dir, p));
        let pid_file = svc_cfg
            .pid_file
            .as_deref()
            .map(|p| resolve_under(config_dir, p));

        let mut pid = None;
        if let Some(start_cmd) = &svc_cfg.start {
            match start_managed_service(
                svc_name,
                svc_cfg,
                start_cmd,
                &base_url,
                log_file.as_deref(),
                pid_file.as_deref(),
                config_dir,
                &evidence_dir,
                config,
                spec,
                &provider_env,
                pg_proxy.as_ref(),
            ) {
                Ok(handle) => {
                    pid = Some(handle.child.id());
                    managed.handles.push(handle);
                }
                Err(e) => {
                    let result = early_inconclusive(
                        spec,
                        &evidence_dir,
                        format!("service '{svc_name}' startup: {e:#}"),
                    );
                    return Ok(interleave::explain(pg_proxy.as_ref(), result));
                }
            }
        } else if let Some(hc) = &svc_cfg.healthcheck
            && let Err(e) = wait_for_healthcheck(&base_url, hc, None)
        {
            return Ok(early_inconclusive(
                spec,
                &evidence_dir,
                format!("service '{svc_name}' healthcheck: {e:#}"),
            ));
        }

        resolved_services.insert(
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

    if let Err(e) = interleave::check_redirected(pg_proxy.as_ref()) {
        let result = early_inconclusive(spec, &evidence_dir, format!("{e:#}"));
        return Ok(interleave::blame_spec(result));
    }

    // 3. Optional Redis FLUSHALL on reset.
    if let (Some(redis_cfg), Some(ep)) = (&config.redis, &redis_endpoint)
        && redis_cfg.flush_on_reset
        && let Err(e) = ep.flushall()
    {
        return Ok(early_inconclusive(
            spec,
            &evidence_dir,
            format!("redis flush_on_reset: {e:#}"),
        ));
    }

    // 4. Optional Level 1 reset command.
    if let Some(reset_cmd) = &config.reset {
        let mut reset_env = BTreeMap::new();
        if let Some(db_url) = &database_url {
            reset_env.insert("DATABASE_URL".to_string(), db_url.clone());
        }
        if let Some(redis_cfg) = &config.redis
            && let Some(r_url) = &redis_cfg.url
        {
            reset_env.insert("REDIS_URL".to_string(), r_url.clone());
        }
        match run_shell_command(reset_cmd, config_dir, &reset_env) {
            Ok(out) if out.status.success() => {}
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                return Ok(early_inconclusive(
                    spec,
                    &evidence_dir,
                    format!(
                        "reset command exited with {}: {}",
                        out.status,
                        redact::redact_text(stderr.trim())
                    ),
                ));
            }
            Err(e) => {
                return Ok(early_inconclusive(
                    spec,
                    &evidence_dir,
                    format!("reset command failed: {e:#}"),
                ));
            }
        }
    }

    if let Some(chaos) = &running_chaos {
        let svc_urls: BTreeMap<String, String> = resolved_services
            .iter()
            .map(|(k, v)| (k.clone(), v.base_url.clone()))
            .collect();
        chaos.set_service_urls(&svc_urls);
    }

    let mut applied_env = spec.requires.env.clone();
    applied_env.extend(provider_env);

    let chaos_handles = running_chaos
        .as_ref()
        .map(RunningChaosProviders::handles)
        .unwrap_or_default();

    let target = RunTarget {
        root_dir: config_dir.to_path_buf(),
        config_dir: config_dir.to_path_buf(),
        spec_dir: spec_dir.map(Path::to_path_buf),
        services: resolved_services,
        database_url,
        redis: redis_endpoint,
        aws: resolved_aws,
        runtime_templates,
        providers: provider_records,
        chaos_providers: chaos_handles,
        applied_flags: spec.requires.flags.clone(),
        applied_env,
        sha: None,
        slot: 0,
        require_git_tracked_files: config_dir.join(".git").exists(),
        skip_formal,
        stand_ins: running_stand_ins.handles(),
        pg_proxy,
    };

    let startup_ms = millis(started.elapsed());
    let mut result = execute(spec, config, &target, &evidence_dir);
    let teardown_started = Instant::now();
    drop(managed);
    drop(running_containers);
    drop(running_providers);
    drop(running_stand_ins);
    drop(running_chaos);
    if let Ok(r) = &mut result {
        r.phases.startup_ms = startup_ms;
        r.phases.teardown_ms = millis(teardown_started.elapsed());
    }
    result
}

fn early_inconclusive(spec: &ReproductionSpec, evidence_dir: &Path, reason: String) -> RunResult {
    early_inconclusive_stage(spec, evidence_dir, "level 1 startup", reason)
}

pub(crate) fn early_inconclusive_stage(
    spec: &ReproductionSpec,
    evidence_dir: &Path,
    stage: &str,
    reason: String,
) -> RunResult {
    let steps_file = evidence_dir.join("steps.jsonl");
    if let Ok(mut writer) = EvidenceWriter::create(&steps_file) {
        let _ = write_evidence(
            &mut writer,
            &EvidenceLine {
                step: 0,
                kind: "lifecycle",
                name: stage,
                role: Role::Setup,
                sent: Value::Null,
                received: Value::Null,
                duration_ms: 0,
                verdict: "error",
                detail: &reason,
                interleave: None,
            },
            &[],
        );
        let _ = writer.rewrite(&[]);
    }
    RunResult {
        spec_id: spec.id.clone(),
        outcome: Outcome::Inconclusive,
        summary: append_forged_ip_notice(spec, reason),
        evidence_dir: evidence_dir.to_path_buf(),
        steps_dir: evidence_dir.to_path_buf(),
        steps_file,
        duration_ms: 0,
        cause: Some(Cause::Environment),
        phases: PhaseTimings::default(),
        warning: None,
        reused_environment: false,
        proofs: BTreeMap::new(),
        forged_ip: spec.requires.forge_origin_ip,
        formal: None,
        replay: None,
        interleave: None,
        formal_report: None,
        observations: Vec::new(),
        secrets: Vec::new(),
    }
    .redacted()
}

pub(crate) fn infer_required_services(
    spec: &ReproductionSpec,
    config: &ProjectConfig,
) -> Vec<String> {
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

pub(super) fn resolve_under(base: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    }
}

fn resolve_service_url(name: &str, svc: &ServiceConfig) -> Result<String> {
    if let Some(url) = &svc.url {
        return Ok(url.trim_end_matches('/').to_string());
    }
    if let Some(port) = svc.port {
        return Ok(format!("http://127.0.0.1:{port}"));
    }
    bail!("service '{name}' has neither url nor port configured")
}

fn resolve_database_url(db: &DatabaseConfig) -> Result<String> {
    if let Some(url) = &db.url {
        return Ok(url.clone());
    }
    let port = db
        .port
        .ok_or_else(|| anyhow::anyhow!("database requires url or port"))?;
    if db.kind == DatabaseKind::Mysql {
        return mysql_db::url_of(db, port);
    }
    let dbname = db
        .database
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("database requires url or database name"))?;
    let mut dsn = format!(
        "host={} port={port} dbname={dbname} connect_timeout=5",
        db.host
    );
    if let Some(role) = &db.role {
        dsn.push_str(&format!(" user={} password={}", role.name, role.password));
    }
    Ok(dsn)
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

fn parse_host_port(authority: &str, default_port: u16) -> Result<(&str, u16)> {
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

fn parse_url_port(url: &str) -> Option<u16> {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))?;
    let authority = rest.split('/').next()?;
    let default = if url.starts_with("https://") { 443 } else { 80 };
    parse_host_port(authority, default).ok().map(|(_, p)| p)
}

#[allow(clippy::too_many_arguments)]
fn start_managed_service(
    name: &str,
    svc: &ServiceConfig,
    start_cmd: &str,
    base_url: &str,
    log_file: Option<&Path>,
    pid_file: Option<&Path>,
    config_dir: &Path,
    evidence_dir: &Path,
    config: &ProjectConfig,
    spec: &ReproductionSpec,
    provider_env: &BTreeMap<String, String>,
    pg_proxy: Option<&Arc<PgProxy>>,
) -> Result<ManagedServiceHandle> {
    let port_to_check = svc.port.or_else(|| parse_url_port(base_url));
    if let Some(port) = port_to_check
        && provider::is_port_busy(port)
    {
        bail!("service '{name}' loopback port 127.0.0.1:{port} is already in use before start");
    }

    let cwd = svc
        .cwd
        .as_deref()
        .map(|p| resolve_under(config_dir, p))
        .unwrap_or_else(|| config_dir.to_path_buf());

    let effective_log = log_file
        .map(Path::to_path_buf)
        .unwrap_or_else(|| evidence_dir.join(format!("service-{name}.log")));
    if let Some(parent) = effective_log.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Truncate log so `log` steps see only output from this run.
    let log_out = std::fs::File::create(&effective_log)
        .with_context(|| format!("failed to create service log {}", effective_log.display()))?;
    let log_err = log_out.try_clone()?;

    let mut env = env_guard::dead_proxy_env(&config.env_guard);
    if let Some(port) = svc.port {
        env.insert("PORT".to_string(), port.to_string());
    }
    for (k, v) in &svc.env {
        let rendered = match svc.port {
            Some(port) => v.replace("{{port}}", &port.to_string()),
            None => v.clone(),
        };
        env.insert(k.clone(), rendered);
    }
    for (k, v) in &spec.requires.flags {
        env.insert(k.clone(), v.clone());
    }
    for (k, v) in &spec.requires.env {
        env.insert(k.clone(), v.clone());
    }
    for (k, v) in provider_env {
        env.insert(k.clone(), v.clone());
    }

    let mut cmd = build_shell_command(start_cmd, true);
    cmd.current_dir(&cwd)
        .envs(&env)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_out))
        .stderr(Stdio::from(log_err));
    interleave::redirect(pg_proxy, &mut cmd);

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn start command for service '{name}'"))?;

    if let Some(pf) = pid_file {
        if let Some(parent) = pf.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let _ = std::fs::write(pf, child.id().to_string());
    }

    let ready = if let Some(hc) = &svc.healthcheck {
        wait_for_healthcheck(base_url, hc, Some(&mut child))
    } else if let Some(port) = svc.port.or_else(|| parse_url_port(base_url)) {
        wait_for_tcp_port(port, Duration::from_secs(30), &mut child)
    } else {
        Ok(())
    };

    if let Err(e) = ready {
        let _ = child.kill();
        let _ = child.wait();
        let tail = std::fs::read_to_string(&effective_log).unwrap_or_default();
        let trimmed = tail.trim();
        if trimmed.is_empty() {
            return Err(e);
        }
        return Err(e.context(format!(
            "service log output: {}",
            redact::redact_text(trimmed)
        )));
    }

    Ok(ManagedServiceHandle {
        child,
        stop_cmd: svc.stop.clone(),
        cwd,
        pid_file: pid_file.map(Path::to_path_buf),
    })
}

pub(crate) fn wait_for_healthcheck(
    base_url: &str,
    hc: &crate::config::HealthcheckConfig,
    mut child: Option<&mut Child>,
) -> Result<()> {
    let url = format!("{}{}", base_url.trim_end_matches('/'), hc.path);
    let timeout = Duration::from_secs(hc.timeout_s);
    let interval = Duration::from_millis(hc.interval_ms);
    let start = Instant::now();
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(5))
        .redirects(0)
        .build();

    loop {
        if let Some(ch) = child.as_deref_mut()
            && let Some(status) = ch.try_wait()?
        {
            bail!("service exited with {status} before healthcheck {url} succeeded");
        }
        match agent.get(&url).call() {
            Ok(resp) if resp.status() == hc.status => return Ok(()),
            Err(ureq::Error::Status(status, _)) if status == hc.status => return Ok(()),
            _ => {}
        }
        if start.elapsed() >= timeout {
            bail!(
                "healthcheck {url} did not return status {} within {}s",
                hc.status,
                hc.timeout_s
            );
        }
        sleep(interval.min(timeout - start.elapsed()));
    }
}

fn wait_for_tcp_port(port: u16, timeout: Duration, child: &mut Child) -> Result<()> {
    let start = Instant::now();
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    loop {
        if let Some(status) = child.try_wait()? {
            bail!("service exited with {status} before listening on 127.0.0.1:{port}");
        }
        if TcpStream::connect_timeout(&addr, Duration::from_millis(150)).is_ok() {
            return Ok(());
        }
        if start.elapsed() >= timeout {
            bail!(
                "service did not listen on 127.0.0.1:{port} within {}s",
                timeout.as_secs()
            );
        }
        sleep(Duration::from_millis(100));
    }
}

pub(crate) fn build_shell_command(command: &str, prefer_exec: bool) -> Command {
    #[cfg(unix)]
    {
        let mut cmd = Command::new("sh");
        let script = if prefer_exec && can_prepend_exec(command) {
            format!("exec {command}")
        } else {
            command.to_string()
        };
        cmd.arg("-c").arg(script);
        cmd
    }
    #[cfg(windows)]
    {
        let _ = prefer_exec;
        let mut cmd = Command::new("cmd");
        cmd.arg("/C").arg(command);
        cmd
    }
}

#[cfg(unix)]
fn can_prepend_exec(command: &str) -> bool {
    let trimmed = command.trim();
    if trimmed.is_empty() || trimmed.starts_with("exec ") {
        return false;
    }
    let first_tok = trimmed.split_whitespace().next().unwrap_or("");
    if first_tok.contains('=') {
        return false;
    }
    !trimmed
        .chars()
        .any(|c| matches!(c, ';' | '&' | '|' | '\n' | '(' | ')' | '`'))
        && !trimmed.contains("$(")
}

pub(crate) fn run_shell_command(
    command: &str,
    cwd: &Path,
    extra_env: &BTreeMap<String, String>,
) -> Result<std::process::Output> {
    let mut cmd = build_shell_command(command, false);
    cmd.current_dir(cwd).envs(extra_env).stdin(Stdio::null());
    cmd.output()
        .with_context(|| format!("failed to execute shell command '{command}'"))
}
