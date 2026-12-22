use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};

use crate::aws::ResolvedAwsConfig;
use crate::chaos::{self, RunningChaosProviders};
use crate::config::{HookSpec, ServiceConfig};
use crate::containers::RunningContainers;
use crate::env_guard::{self, EnvOrigin};
use crate::interleave::{self, PgProxy};
use crate::provider::{self, RunningProviders};
use crate::redact;
use crate::runner::{self, ResolvedService, RunResult, RunTarget};
use crate::spec::ReproductionSpec;

use super::context::SlotContext;
use super::process::{
    Level2ServicesGuard, SlotManagedChild, read_pid_file, run_command_with_timeout,
    stop_managed_children, wait_for_port_open,
};
use super::state::SlotReservation;
use super::util::{
    attach_run_replay, create_unique_dir, random_hex_32, resolve_under, utc_timestamp,
};
use super::{DEFAULT_PORT_WAIT_TIMEOUT, HOOK_OUTPUT_CAP, RunOnceOptions, Workbench};

impl Workbench {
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
        self.run_hook_with_proxy(
            hook_name,
            hook,
            ctx,
            flags,
            extra_env,
            template_extra,
            secrets,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn run_hook_with_proxy(
        &self,
        hook_name: &str,
        hook: &HookSpec,
        ctx: &SlotContext,
        flags: &BTreeMap<String, String>,
        extra_env: &BTreeMap<String, String>,
        template_extra: &BTreeMap<String, String>,
        secrets: &[String],
        pg_proxy: Option<&Arc<PgProxy>>,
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

        interleave::redirect(pg_proxy, &mut cmd);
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
    ///
    /// A step with `interleave.schedules` repeats all of this once per schedule.
    pub fn run_once(&self, spec: &ReproductionSpec, opts: RunOnceOptions<'_>) -> Result<RunResult> {
        interleave::search(spec, |spec| {
            if let Some(dir) = opts.out_dir.filter(|_| interleave::is_used(spec)) {
                // A run that stops before its formal check leaves no report behind to replace it.
                let _ = std::fs::remove_file(dir.join("formal.json"));
            }
            self.run_clean(spec, opts.clone())
        })
    }

    fn run_clean(&self, spec: &ReproductionSpec, opts: RunOnceOptions<'_>) -> Result<RunResult> {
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

        let pg_proxy = match ctx
            .database_url(&self.config)
            .and_then(|url| interleave::start(spec, url.as_deref()))
        {
            Ok(p) => p,
            Err(e) => return fail_early(format!("interleave: {e:#}")),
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
            if let Err(e) = self.run_hook_with_proxy(
                "up",
                up_hook,
                ctx,
                &spec.requires.flags,
                &applied_env,
                &tpl_extra,
                &[],
                pg_proxy.as_ref(),
            ) {
                return fail_early(format!(
                    "up: {}",
                    interleave::explain(pg_proxy.as_ref(), &e)
                ));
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
                        pg_proxy.as_ref(),
                    ) {
                        Ok(child) => managed_children.push(child),
                        Err(e) => {
                            stop_managed_children(&mut managed_children);
                            return fail_early(format!(
                                "service '{svc_name}' startup: {}",
                                interleave::explain(pg_proxy.as_ref(), &e)
                            ));
                        }
                    }
                }
            }
        }

        if let Err(e) = interleave::check_redirected(pg_proxy.as_ref()) {
            stop_managed_children(&mut managed_children);
            return fail_early(format!("{e:#}"));
        }

        // 9. Post-up verification (healthchecks + dead-proxy via pid_file).
        let mut resolved_services = match self.verify_services_up(ctx, &required_services) {
            Ok(s) => s,
            Err(e) => {
                stop_managed_children(&mut managed_children);
                return fail_early(format!(
                    "post-up verification: {}",
                    interleave::explain(pg_proxy.as_ref(), &e)
                ));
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
            pg_proxy,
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

    pub(super) fn write_slot_env_file(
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
        pg_proxy: Option<&Arc<PgProxy>>,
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
        interleave::redirect(pg_proxy, &mut cmd);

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
}
