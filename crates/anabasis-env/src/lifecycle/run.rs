use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};

use crate::config::{HookSpec, ServiceConfig};
use crate::env_guard::{self, EnvOrigin};
use crate::interleave::{self, PgProxy};
use crate::provider::{self};
use crate::redact::{self, RawLog};
use crate::services::ResolvedService;

use super::context::SlotContext;
use super::process::{SlotManagedChild, read_pid_file, run_command_with_timeout};
use super::retry::DEFAULT_TRANSIENT_RETRY;
use super::util::resolve_under;
use super::{DEFAULT_PORT_WAIT_TIMEOUT, HOOK_OUTPUT_CAP, Workbench};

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

    /// [`Self::run_hook`] with nothing besides the slot.
    pub fn run_plain_hook(
        &self,
        hook_name: &str,
        hook: &HookSpec,
        ctx: &SlotContext,
    ) -> Result<String> {
        let none = BTreeMap::new();
        self.run_hook(hook_name, hook, ctx, &none, &none, &none, &[])
    }

    #[allow(clippy::too_many_arguments)]
    pub fn run_hook_with_proxy(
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
        let ctx = &ctx.behind(pg_proxy);
        for (k, v) in flags {
            env_guard::validate_env(EnvOrigin::Flag, k, v, &self.config.env_guard)?;
        }
        for (k, v) in extra_env {
            env_guard::validate_env(EnvOrigin::Env, k, v, &self.config.env_guard)?;
        }

        let command_str = ctx
            .render_template(hook.command(), "", template_extra)
            .with_context(|| format!("lifecycle.{hook_name} command template"))?;

        let (cwd, timeout, hook_env) = match hook {
            HookSpec::Command(_) => (ctx.worktree.clone(), None, BTreeMap::new()),
            HookSpec::Detailed(d) => {
                let cwd = match &d.cwd {
                    Some(raw) => {
                        let rendered = ctx
                            .render_template(raw, "", template_extra)
                            .with_context(|| format!("lifecycle.{hook_name}.cwd template"))?;
                        resolve_under(&ctx.worktree, &rendered)
                    }
                    None => ctx.worktree.clone(),
                };
                let mut rendered_env = BTreeMap::new();
                for (k, v) in &d.env {
                    let val = ctx
                        .render_template(v, "", template_extra)
                        .with_context(|| format!("lifecycle.{hook_name}.env.{k} template"))?;
                    rendered_env.insert(k.clone(), val);
                }
                (cwd, d.timeout_s.map(Duration::from_secs), rendered_env)
            }
        };

        let slot_env = ctx.render_slot_env(&self.config)?;
        // `lifecycle.prepare` installs dependencies (e.g. cold cache) so it does not receive
        // `dead_proxy` by default; all other hooks (`build`, `up`, `reset`, etc.) enforce it.
        let apply_dead_proxy = hook_name != "prepare";
        let dead_proxy = if apply_dead_proxy {
            env_guard::dead_proxy_env(&self.config.env_guard)
        } else {
            BTreeMap::new()
        };

        let mut cmd = crate::shell::build_shell_command(&command_str, true);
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
                crate::shell::wait_for_healthcheck(&base_url, hc, None)
                    .with_context(|| format!("service '{svc_name}' healthcheck"))?;
            } else if let Some(&port) = ctx.service_ports.get(svc_name) {
                provider::wait_port_open("service", port, DEFAULT_PORT_WAIT_TIMEOUT, None)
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

            // The first step looks at the one that was started here, which got the proxy from us.
            if let Some(pid) = pid.filter(|_| !self.config.starts(svc_name)) {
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

    /// Runs `lifecycle.reset_reused`, with the database already gone: the services are still up, and
    /// what they do meanwhile must not reach the next run.
    pub fn empty_reused(&self, ctx: &SlotContext) -> Result<()> {
        let lifecycle = self.config.lifecycle.as_ref();
        let Some(hook) = lifecycle.and_then(|l| l.reset_reused.as_ref()) else {
            return Ok(());
        };
        self.drop_cloned_database(ctx)?;
        self.run_plain_hook("reset_reused", hook, ctx)?;
        Ok(())
    }

    /// Longest total wait for a transient environment error (`lifecycle.transient_retry_s`).
    pub fn transient_budget(&self) -> Duration {
        self.config
            .lifecycle
            .as_ref()
            .and_then(|l| l.transient_retry_s)
            .map_or(DEFAULT_TRANSIENT_RETRY, Duration::from_secs)
    }

    pub fn clear_service_logs(&self, ctx: &SlotContext) -> Result<()> {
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

    /// Empties service logs in place. A reused service keeps its file open, so deleting the
    /// file would leave the log steps reading a file the service no longer writes to.
    pub fn truncate_service_logs(&self, ctx: &SlotContext) -> Result<()> {
        for svc in self.config.services.values() {
            if let Some(raw_log) = &svc.log_file {
                let path = ctx.resolve_worktree_path(raw_log)?;
                match std::fs::OpenOptions::new().write(true).open(&path) {
                    Ok(file) => file.set_len(0)?,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        Ok(())
    }

    pub fn write_slot_env_file(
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
    pub fn start_slot_managed_service(
        &self,
        name: &str,
        svc: &ServiceConfig,
        start_cmd: &str,
        ctx: &SlotContext,
        evidence_dir: &Path,
        flags: &BTreeMap<String, String>,
        extra_env: &BTreeMap<String, String>,
        port_wait: Duration,
        pg_proxy: Option<&Arc<PgProxy>>,
    ) -> Result<SlotManagedChild> {
        let ctx = &ctx.behind(pg_proxy);
        let port = ctx.service_ports.get(name).copied();
        if let Some(p) = port
            && !provider::wait_port_free(p, port_wait)
        {
            bail!(
                "service '{name}' loopback port 127.0.0.1:{p} is already in use before start \
                 (still busy after waiting {}s)",
                port_wait.as_secs_f32()
            );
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
        // Created empty, then reopened in append mode so the service keeps writing at the end
        // of the file even after a later spec's `truncate_service_logs` empties it.
        File::create(&log_file)?;
        let own_log = svc.log_file.is_none().then(|| RawLog(log_file.clone()));
        let log_out = std::fs::OpenOptions::new().append(true).open(&log_file)?;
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
        let mut cmd = crate::shell::build_shell_command(&rendered_cmd, true);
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
            _log: own_log,
        })
    }
}
