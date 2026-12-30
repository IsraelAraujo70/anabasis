use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::aws::ResolvedAwsConfig;
use crate::cause::millis;
use crate::chaos::{self, RunningChaosProviders};
use crate::config::{ProjectConfig, ServiceConfig};
use crate::containers::RunningContainers;
use crate::env_guard;
use crate::interleave::{self, PgProxy};
use crate::lifecycle::{SlotContext, resolve_under};
use crate::provider::{self, RunningProviders};
use crate::redact::{self, EvidenceWriter, RawLog};
use crate::services::{
    infer_required_services, parse_url_port, resolve_database_url, resolve_redis_endpoint,
    resolve_service_url,
};
use crate::shell::{build_shell_command, run_shell_command, wait_for_healthcheck};
use crate::spec::{ReproductionSpec, Role};

use super::{
    EvidenceLine, ResolvedService, RunResult, RunTarget, append_forged_ip_notice, execute,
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
    /// Its log, when it is in the evidence, redacted once it ended.
    _log: Option<RawLog>,
}

struct ManagedServices {
    handles: Vec<ManagedServiceHandle>,
}

impl Drop for ManagedServices {
    fn drop(&mut self) {
        for handle in self.handles.iter_mut().rev() {
            let (stop_cmd, cwd) = (&handle.stop_cmd, &handle.cwd);
            provider::end_child(&mut handle.child, || {
                if let Some(stop_cmd) = stop_cmd {
                    let _ = run_shell_command(stop_cmd, cwd, &BTreeMap::new());
                }
            });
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
        .map(|db| resolve_database_url(db, &config.env_guard))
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

    let admin_url = match interleave::is_used(spec) {
        true => slot_ctx.database_admin_url(config)?,
        false => None,
    };
    let pg_proxy = match interleave::start(spec, database_url.as_deref(), admin_url) {
        Ok(p) => p,
        Err(e) => {
            let result = early_inconclusive(spec, &evidence_dir, format!("interleave: {e:#}"));
            return Ok(crate::interleave_search::blame_spec(result));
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
                    return Ok(crate::interleave_search::explain(pg_proxy.as_ref(), result));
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
        return Ok(crate::interleave_search::blame_spec(result));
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
    let summary = append_forged_ip_notice(spec, reason);
    RunResult::not_started(spec, summary, evidence_dir, steps_file)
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
    let own_log = log_file.is_none().then(|| RawLog(effective_log.clone()));

    let mut env = env_guard::dead_proxy_env(&config.env_guard);
    if let Some(port) = svc.port {
        env.insert("PORT".to_string(), port.to_string());
    }
    for (k, v) in &svc.env {
        let rendered = match svc.port {
            Some(port) => v.replace("{{port}}", &port.to_string()),
            None => v.clone(),
        };
        let database_port = interleave::port_of(pg_proxy, config);
        let rendered = match database_port {
            Some(port) => rendered.replace("{{interleave.port}}", &port.to_string()),
            None => rendered,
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
        provider::wait_port_open("service", port, Duration::from_secs(30), Some(&mut child))
    } else {
        Ok(())
    };

    if let Err(e) = ready {
        provider::end_child(&mut child, || {});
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
        _log: own_log,
    })
}
