use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

use crate::aws::ResolvedAwsConfig;
use crate::cause::{Cause, PhaseTimings, millis};
use crate::chaos::{self, RunningChaosProviders};
use crate::config::{HookSpec, ServiceConfig};
use crate::containers::RunningContainers;
use crate::env_guard::{self, EnvOrigin};
use crate::interleave::{self, PgProxy};
use crate::provider::{self, RunningProviders};
use crate::redact;
use crate::runner::{self, Outcome, ResolvedService, RunResult, RunTarget};
use crate::spec::{ReproductionSpec, Step};

use super::context::SlotContext;
use super::process::{
    Level2ServicesGuard, SlotManagedChild, read_pid_file, run_command_with_timeout,
    wait_for_port_open,
};
use super::retry::{self, DEFAULT_TRANSIENT_RETRY, retry_default};
use super::state::SlotReservation;
use super::util::{
    attach_run_replay, create_unique_dir, random_hex_32, resolve_under, utc_timestamp,
};
use super::warm::{WarmEnvironment, WarmParts, environment_key_for};
use super::{DEFAULT_PORT_WAIT_TIMEOUT, HOOK_OUTPUT_CAP, RunOnceOptions, Workbench};

/// How a run relates to the suite worker's reusable environment.
enum WarmMode<'a> {
    /// Cold start, full teardown (every run outside a reusing suite).
    Off,
    /// Use the kept environment when it matches and is healthy; keep it again after a pass.
    Reuse(&'a WarmEnvironment),
    /// Always start a new environment; keep it afterwards only when `retain` is set.
    Fresh {
        warm: &'a WarmEnvironment,
        retain: bool,
    },
}

/// Moves the evidence of `result` from `dir` to a new `dir/reused`, to leave `dir` to the repeat.
/// `dir` may be a folder of the user, so only what a run writes is touched.
fn set_aside(dir: &Path, result: &mut RunResult) -> Result<()> {
    let aside = create_unique_dir(dir, "reused")?;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let text = name.to_string_lossy();
        let of_a_run = ["steps.jsonl", "formal.json", "providers.json"].contains(&&*text)
            || ["replay.", "provider-", "service-", "chaos-"]
                .iter()
                .any(|prefix| text.starts_with(prefix));
        if of_a_run && entry.file_type()?.is_file() {
            std::fs::rename(entry.path(), aside.join(&name))?;
        }
    }
    let report = result.formal.as_mut().map(|f| &mut f.report_path);
    let paths = [
        &mut result.evidence_dir,
        &mut result.steps_dir,
        &mut result.steps_file,
    ];
    for path in paths.into_iter().chain(&mut result.replay).chain(report) {
        if let Ok(inside) = path.strip_prefix(dir) {
            *path = aside.join(inside);
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Phase {
    Teardown,
    Database,
    Startup,
}

/// Accumulates wall-clock time per lifecycle phase, one lap at a time.
struct PhaseClock {
    phases: PhaseTimings,
    mark: Instant,
}

impl PhaseClock {
    fn new() -> Self {
        Self {
            phases: PhaseTimings::default(),
            mark: Instant::now(),
        }
    }

    /// Charges the time since the previous lap to `phase`.
    fn lap(&mut self, phase: Phase) {
        let ms = millis(self.mark.elapsed());
        match phase {
            Phase::Teardown => self.phases.teardown_ms += ms,
            Phase::Database => self.phases.database_ms += ms,
            Phase::Startup => self.phases.startup_ms += ms,
        }
        self.mark = Instant::now();
    }

    /// Forgets the time since the previous lap (it was measured elsewhere).
    fn skip(&mut self) {
        self.mark = Instant::now();
    }
}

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
    /// A step with `interleave.schedules` repeats all of this once per schedule, and with
    /// `lifecycle.reuse_environment` the schedules after the first may share their services.
    pub fn run_once(&self, spec: &ReproductionSpec, opts: RunOnceOptions<'_>) -> Result<RunResult> {
        self.check_sha(&opts)?;
        let own = opts.reuse_between_schedules
            && opts.warm.is_none()
            && opts.reservation.is_none()
            && self.reuse_environment_enabled()
            && interleave::is_used(spec);
        // Drop order: the services stop before the slot they run on is given back.
        let own_reservation = if own { self.reserve_for(&opts)? } else { None };
        let own_warm = own.then(WarmEnvironment::new);
        let opts = RunOnceOptions {
            reservation: opts.reservation.or(own_reservation.as_deref()),
            warm: opts.warm.or(own_warm.as_ref()),
            ..opts
        };

        let kept = || !opts.fresh_environment && opts.warm.is_some_and(WarmEnvironment::is_warm);
        interleave::search(spec, kept, |spec, fresh| {
            if let Some(dir) = opts.out_dir.filter(|_| interleave::is_used(spec)) {
                // A run that stops before its formal check leaves no report behind to replace it.
                let _ = std::fs::remove_file(dir.join("formal.json"));
            }
            let opts = RunOnceOptions {
                fresh_environment: opts.fresh_environment || fresh,
                ..opts.clone()
            };
            let result = self.run_clean(spec, opts.clone())?;
            if result.reused_environment
                && result.outcome != Outcome::Pass
                && (opts.confirm_reused || interleave::is_used(spec))
            {
                return self.confirm_in_new_environment(spec, result, opts);
            }
            Ok(result)
        })
    }

    /// Repeats in a brand-new environment a run that did not pass in a reused one, so that state
    /// the run before left in the services is not taken for a failure. The repeat decides, but a
    /// failure of the product that it does not show is `Inconclusive`, and never a pass.
    fn confirm_in_new_environment(
        &self,
        spec: &ReproductionSpec,
        mut reused: RunResult,
        opts: RunOnceOptions<'_>,
    ) -> Result<RunResult> {
        if let Some(dir) = opts.out_dir {
            set_aside(dir, &mut reused)?;
        }
        if reused.outcome == Outcome::Inconclusive
            && reused.cause == Some(Cause::Environment)
            && let Some(warm) = opts.warm
        {
            warm.note_repeat(&reused.summary);
        }
        let mut fresh = self.run_clean(
            spec,
            RunOnceOptions {
                fresh_environment: true,
                ..opts
            },
        )?;
        let mut phases = reused.phases;
        phases.add(&fresh.phases);
        if fresh.outcome == Outcome::Pass
            && (reused.outcome == Outcome::Fail || reused.cause == Some(Cause::Product))
        {
            reused.summary = format!(
                "did not pass in a reused environment and passed in a new one: either the behavior \
                 is intermittent, or state the run before left inside the service caused it (if \
                 so, set `requires.fresh_environment: true`). What was seen: {}",
                reused.summary
            );
            reused.outcome = Outcome::Inconclusive;
            reused.cause = Some(Cause::Product);
            reused.phases = phases;
            // The repeat was already made.
            reused.reused_environment = false;
            return Ok(reused);
        }
        let note = format!(
            "repeated in a new environment, because in a reused one it did not pass: {}",
            reused.summary
        );
        fresh.warning = Some(match fresh.warning.take() {
            Some(own) => format!("{own}; {note}"),
            None => note,
        });
        fresh.phases = phases;
        Ok(fresh)
    }

    fn check_sha(&self, opts: &RunOnceOptions<'_>) -> Result<()> {
        if let Some(sha) = opts.sha
            && self.repo.is_none()
        {
            bail!(
                "'anabasis run --sha {sha}' requires Level 2 configuration with 'repo' (or --repo)"
            );
        }
        Ok(())
    }

    /// Reserves one slot for the commit the options ask for, or for `HEAD`.
    fn reserve_for(&self, opts: &RunOnceOptions<'_>) -> Result<Option<Arc<SlotReservation>>> {
        let sha = if let Some(sha_ref) = opts.sha {
            self.resolve_sha(sha_ref)?
        } else if self.repo.is_some() {
            self.resolve_sha("HEAD")?
        } else {
            String::new()
        };
        Ok(self.reserve_slots(&[sha.as_str()])?.pop())
    }

    fn run_clean(&self, spec: &ReproductionSpec, opts: RunOnceOptions<'_>) -> Result<RunResult> {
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
            if opts.service_logs {
                let place = |log: &str| Ok(self.config_dir.join(log));
                self.keep_service_logs(spec, &result, place)?;
            }
            if opts.generate_replay {
                attach_run_replay(spec, &mut result, None);
            }
            return Ok(result);
        }

        // Level 2 path: reuse caller's reservation or reserve a fresh slot.
        let owned_reservation: Option<Arc<SlotReservation>> = if opts.reservation.is_some() {
            None
        } else {
            self.reserve_for(&opts)?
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
        if opts.service_logs {
            self.keep_service_logs(spec, &result, |log| ctx.resolve_worktree_path(log))?;
        }
        if opts.generate_replay {
            let sha_opt = (!ctx.sha.is_empty()).then_some(ctx.sha.as_str());
            attach_run_replay(spec, &mut result, sha_opt);
        }
        Ok(result)
    }

    /// What the services wrote, as `service-<name>.log` in the evidence of a run that did not pass.
    /// One without `log_file` that anabasis starts writes there already, and is redacted always.
    fn keep_service_logs(
        &self,
        spec: &ReproductionSpec,
        result: &RunResult,
        place: impl Fn(&str) -> Result<PathBuf>,
    ) -> Result<()> {
        let mut secrets = result.secrets.clone();
        let slots = self.config.slots.iter().flat_map(|s| &s.env);
        let services = self.config.services.values().flat_map(|s| &s.env);
        let env = slots.chain(services).chain(&spec.requires.env);
        let hidden = env.filter(|(name, _)| env_guard::is_credential_env(name));
        secrets.extend(hidden.map(|(_, value)| value.clone()));
        let role = self.config.database.as_ref().and_then(|d| d.role.as_ref());
        secrets.extend(role.map(|r| r.password.clone()));
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));

        for (name, service) in &self.config.services {
            let own = result.evidence_dir.join(format!("service-{name}.log"));
            let from = match &service.log_file {
                Some(_) if result.outcome == Outcome::Pass => continue,
                Some(log) => place(log)?,
                None => own.clone(),
            };
            if from.is_file() {
                crate::redact::log(&from, &own, &secrets)?;
            }
        }
        Ok(())
    }

    /// Runs one spec in `ctx`. With a [`WarmEnvironment`] in `opts` the run takes the environment
    /// kept from the previous one when it matches; a failure is repeated in a brand-new one
    /// (`opts.fresh_environment`), by the suite, which classifies both runs, or by `run_once`.
    fn run_once_in_context(
        &self,
        spec: &ReproductionSpec,
        ctx: &SlotContext,
        opts: &RunOnceOptions<'_>,
    ) -> Result<RunResult> {
        let warm = opts
            .warm
            .filter(|_| opts.worktree_override.is_none() && self.reuse_environment_enabled());
        let mode = match warm {
            None => WarmMode::Off,
            // The spec opted out: never reuse, never keep.
            Some(warm) if spec.requires.fresh_environment => WarmMode::Fresh {
                warm,
                retain: false,
            },
            Some(warm) if opts.fresh_environment => WarmMode::Fresh { warm, retain: true },
            Some(warm) => WarmMode::Reuse(warm),
        };
        let (mut result, reused) = self.run_once_attempt(spec, ctx, opts, mode)?;
        result.reused_environment = reused;
        Ok(result)
    }

    /// One attempt. Returns the result and whether a reused environment served it.
    fn run_once_attempt(
        &self,
        spec: &ReproductionSpec,
        ctx: &SlotContext,
        opts: &RunOnceOptions<'_>,
        mode: WarmMode<'_>,
    ) -> Result<(RunResult, bool)> {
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

        let required_services = runner::infer_required_services(spec, &self.config);
        let env_key = environment_key_for(spec, &ctx.sha, &required_services);
        let retry_budget = self.transient_budget();
        let mut clock = PhaseClock::new();
        let mut warnings: Vec<String> = Vec::new();

        // Take the kept environment when it is the one this spec needs and still healthy;
        // anything else kept from a previous spec is torn down before a new one starts.
        let mut parts = match &mode {
            WarmMode::Reuse(warm) => match warm.take_matching(&env_key) {
                Some(kept) if self.verify_services_up(ctx, &required_services).is_ok() => {
                    Some(kept)
                }
                _ => None,
            },
            WarmMode::Fresh { warm, .. } => {
                warm.discard();
                None
            }
            WarmMode::Off => None,
        };
        clock.lap(Phase::Teardown);
        if let Some(kept) = &parts {
            if let Some(proxy) = &kept.pg_proxy {
                proxy.next_run();
            }
            if let Err(e) = self.empty_reused(ctx) {
                warnings.push(format!(
                    "started a new environment, because the kept one could not be emptied: {e:#}"
                ));
                parts = None;
            }
            clock.lap(Phase::Startup);
        }
        let reused = parts.is_some();

        let fail_early = |reason: String,
                          phases: PhaseTimings,
                          warnings: &[String]|
         -> Result<(RunResult, bool)> {
            let mut result =
                runner::early_inconclusive_stage(spec, &evidence_dir, "level 2 lifecycle", reason);
            result.phases = phases;
            result.warning = (!warnings.is_empty()).then(|| warnings.join("; "));
            Ok((result, reused))
        };

        let pids_dir = self.provider_pids_dir(ctx.slot, &ctx.worktree)?;
        if let Err(e) = provider::cleanup_leftovers(&pids_dir) {
            clock.lap(Phase::Teardown);
            return fail_early(
                format!("provider leftover cleanup: {e:#}"),
                clock.phases,
                &warnings,
            );
        }

        // 1. Stop any running services on this slot and clear old service log files. A reused
        // environment keeps its services; their logs are truncated further down.
        if !reused {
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
                clock.lap(Phase::Teardown);
                return fail_early(format!("pre-run down: {e:#}"), clock.phases, &warnings);
            }
            // `down` only signals the services; their ports may stay bound for a moment. Give
            // them the retry budget to close so the next `up` does not race a dying process.
            for name in &required_services {
                if let Some(port) = ctx.service_ports.get(name) {
                    let _ = provider::wait_port_free(*port, retry_budget);
                }
            }
            if let Err(e) = self.clear_service_logs(ctx) {
                clock.lap(Phase::Teardown);
                return fail_early(
                    format!("clear service logs: {e:#}"),
                    clock.phases,
                    &warnings,
                );
            }
        }
        clock.lap(Phase::Teardown);

        // 1b. Start managed isolated containers / compose (if configured), reusing any
        // suite-scoped containers already owned by the caller's worker/slot. A reused
        // environment keeps no per-run containers (see `keep` below), so for it this only
        // re-checks the suite-scoped ones and re-runs their `setup` hooks, exactly as a
        // cold run would.
        match RunningContainers::start_for_run(
            &self.config,
            ctx,
            &self.config_dir,
            opts.reused_containers,
        ) {
            Ok(c) => match parts.as_mut() {
                Some(kept) => kept.containers = c,
                None => {
                    let mut fresh = WarmParts::cold();
                    fresh.containers = c;
                    parts = Some(fresh);
                }
            },
            Err(e) => {
                clock.lap(Phase::Startup);
                return fail_early(
                    format!("containers startup: {e:#}"),
                    clock.phases,
                    &warnings,
                );
            }
        }
        let mut parts = parts.expect("environment parts are present after container startup");
        clock.lap(Phase::Startup);

        // 2. Ensure Postgres template DB exists and matches this SHA.
        if let Err(e) = self.ensure_template(ctx, &required_services, opts.allow_template_create) {
            clock.lap(Phase::Database);
            return fail_early(format!("database template: {e:#}"), clock.phases, &warnings);
        }
        clock.lap(Phase::Database);

        // 3. Optional build hook (runs on mutant worktrees or once per clean worktree/SHA).
        // A reused environment is already built.
        if !reused
            && let Some(build_hook) = self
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
                    clock.lap(Phase::Startup);
                    return fail_early(format!("build: {e:#}"), clock.phases, &warnings);
                }
                if opts.worktree_override.is_none() {
                    if let Some(parent) = stamp.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let _ = std::fs::write(&stamp, &build_key);
                }
            }
        }

        // 4. Optional ephemeral infra reset hook (e.g. recreate Kafka/Zookeeper). Runs on every
        // spec, reused environment or not: it is how that infrastructure goes back to clean. In a
        // reused one `reset_reused`, which already ran, takes its place.
        let lifecycle = self.config.lifecycle.as_ref();
        if let Some(reset_hook) = lifecycle
            .filter(|l| !reused || l.reset_reused.is_none())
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
            clock.lap(Phase::Startup);
            return fail_early(format!("reset: {e:#}"), clock.phases, &warnings);
        }
        clock.lap(Phase::Startup);

        // 5. Clone clean database from template (if configured).
        if let Err(e) = self.clone_from_template(ctx) {
            clock.lap(Phase::Database);
            return fail_early(format!("database clone: {e:#}"), clock.phases, &warnings);
        }

        // 6. Flush Redis on reset (if configured).
        let redis_endpoint = match ctx.redis_endpoint(&self.config) {
            Ok(ep) => ep,
            Err(e) => {
                clock.lap(Phase::Database);
                return fail_early(format!("redis config: {e:#}"), clock.phases, &warnings);
            }
        };
        if let (Some(redis_cfg), Some(ep)) = (&self.config.redis, &redis_endpoint)
            && redis_cfg.flush_on_reset
            && let Err(e) = ep.flushall()
        {
            clock.lap(Phase::Database);
            return fail_early(
                format!("redis flush_on_reset: {e:#}"),
                clock.phases,
                &warnings,
            );
        }
        // After the database, so that what a kept service logged about losing it goes too.
        if reused && let Err(e) = self.truncate_service_logs(ctx) {
            clock.lap(Phase::Database);
            return fail_early(
                format!("reset service logs: {e:#}"),
                clock.phases,
                &warnings,
            );
        }
        clock.lap(Phase::Database);

        // 7. Start fake providers (loopback-only, shifted by slot offset). Always fresh
        // processes, so a reused environment never sees a provider's previous state.
        let search_roots = [&ctx.worktree as &Path, &self.config_dir as &Path];
        let running_providers: Option<RunningProviders> = if spec.requires.providers.is_empty() {
            None
        } else {
            let started = retry_default(
                retry_budget,
                retry::is_port_conflict,
                || {
                    provider::start_providers_waiting(
                        &spec.requires.providers,
                        &self.config.providers,
                        &self.config.env_guard,
                        ctx.provider_port_base,
                        &search_roots,
                        &pids_dir,
                        &evidence_dir,
                        retry_budget,
                    )
                },
                || {},
            );
            if started.attempts > 1 && started.result.is_ok() {
                warnings.push(format!(
                    "fake providers started on attempt {} after a transient port error",
                    started.attempts
                ));
            }
            match started.result {
                Ok(p) => Some(p),
                Err(e) => {
                    clock.lap(Phase::Startup);
                    return fail_early(format!("providers: {e:#}"), clock.phases, &warnings);
                }
            }
        };

        // On the ports after those, always the same ones, so that a kept service finds them.
        let stand_ins = &spec.requires.stand_ins;
        let ports = (ctx.provider_port_base, spec.requires.providers.len());
        let running_stand_ins =
            match crate::stand_in::Running::start(stand_ins, ports, &evidence_dir) {
                Ok(running) => running,
                Err(e) => {
                    clock.lap(Phase::Startup);
                    return fail_early(format!("stand-ins: {e:#}"), clock.phases, &warnings);
                }
            };

        let merged_chaos = chaos::merge_chaos_configs(
            &self.config.chaos_providers,
            &spec.requires.chaos_providers,
        );
        let running_chaos: Option<RunningChaosProviders> = if merged_chaos.is_empty() {
            None
        } else {
            let started = retry_default(
                retry_budget,
                retry::is_port_conflict,
                || {
                    chaos::start_chaos_providers(
                        &merged_chaos,
                        &self.config.env_guard,
                        |base| self.config.slot_port(base, ctx.slot),
                        Some(&evidence_dir),
                    )
                },
                || {},
            );
            if started.attempts > 1 && started.result.is_ok() {
                warnings.push(format!(
                    "chaos providers started on attempt {} after a transient port error",
                    started.attempts
                ));
            }
            match started.result {
                Ok(c) => Some(c),
                Err(e) => {
                    clock.lap(Phase::Startup);
                    return fail_early(format!("chaos providers: {e:#}"), clock.phases, &warnings);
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

        let mut applied_env = spec.requires.env.clone();
        applied_env.extend(provider_env);

        // 8. Generate env_file and start services (via `lifecycle.up` or `ServiceConfig.start`).
        // A reused environment already has them running.
        let env_file_path =
            match self.write_slot_env_file(ctx.slot, &spec.requires.flags, &applied_env) {
                Ok(p) => p,
                Err(e) => {
                    clock.lap(Phase::Startup);
                    return fail_early(format!("write env_file: {e:#}"), clock.phases, &warnings);
                }
            };

        // The services of a reused environment go on with the proxy they were started with.
        let started = match parts.pg_proxy.clone() {
            Some(kept) => Ok(Some(kept)),
            None => ctx
                .database_url(&self.config)
                .and_then(|url| interleave::start(spec, url.as_deref())),
        };
        let pg_proxy = match started {
            Ok(p) => p,
            Err(e) => {
                clock.lap(Phase::Startup);
                return fail_early(format!("interleave: {e:#}"), clock.phases, &warnings)
                    .map(|(r, reused)| (interleave::blame_spec(r), reused));
            }
        };
        parts.pg_proxy = pg_proxy.clone();

        if reused {
            // Nothing to start.
        } else if let Some(up_hook) = self.config.lifecycle.as_ref().and_then(|l| l.up.as_ref()) {
            let tpl_extra = BTreeMap::from([
                ("services".to_string(), required_services.join(" ")),
                ("env_file".to_string(), env_file_path.display().to_string()),
            ]);
            // Arm the teardown guard BEFORE running `up` so partial startups are stopped cleanly.
            parts.up_guard = Some(Level2ServicesGuard {
                workbench: self.clone(),
                ctx: ctx.clone(),
                env_file: env_file_path.clone(),
            });
            let down_hook = self.config.lifecycle.as_ref().and_then(|l| l.down.as_ref());
            let up = retry_default(
                retry_budget,
                retry::is_port_conflict,
                || {
                    self.run_hook_with_proxy(
                        "up",
                        up_hook,
                        ctx,
                        &spec.requires.flags,
                        &applied_env,
                        &tpl_extra,
                        &[],
                        pg_proxy.as_ref(),
                    )
                },
                || {
                    // Stop whatever the failed attempt left running before trying again.
                    if let Some(down) = down_hook {
                        let _ = self.run_hook(
                            "down",
                            down,
                            ctx,
                            &BTreeMap::new(),
                            &BTreeMap::new(),
                            &BTreeMap::new(),
                            &[],
                        );
                    }
                },
            );
            if up.attempts > 1 && up.result.is_ok() {
                warnings.push(format!(
                    "lifecycle.up succeeded on attempt {} after a transient port error",
                    up.attempts
                ));
            }
            if let Err(e) = up.result {
                clock.lap(Phase::Startup);
                return fail_early(format!("up: {e:#}"), clock.phases, &warnings)
                    .map(|(r, reused)| (interleave::explain(pg_proxy.as_ref(), r), reused));
            }
        } else {
            // Level 2 config without `lifecycle.up`: fall back to `ServiceConfig.start` on shifted ports.
            for svc_name in &required_services {
                let Some(svc_cfg) = self.config.services.get(svc_name) else {
                    clock.lap(Phase::Startup);
                    return fail_early(
                        format!("unknown service '{svc_name}'"),
                        clock.phases,
                        &warnings,
                    );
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
                        retry_budget,
                        pg_proxy.as_ref(),
                    ) {
                        Ok(child) => parts.managed_children.push(child),
                        Err(e) => {
                            clock.lap(Phase::Startup);
                            return fail_early(
                                format!("service '{svc_name}' startup: {e:#}"),
                                clock.phases,
                                &warnings,
                            )
                            .map(|(r, reused)| {
                                (interleave::explain(pg_proxy.as_ref(), r), reused)
                            });
                        }
                    }
                }
            }
        }

        if let Err(e) = interleave::check_redirected(pg_proxy.as_ref()) {
            clock.lap(Phase::Startup);
            return fail_early(format!("{e:#}"), clock.phases, &warnings)
                .map(|(r, reused)| (interleave::blame_spec(r), reused));
        }

        // 9. Post-up verification (healthchecks + dead-proxy via pid_file). The healthcheck
        // and port-readiness waits already tolerate a slow start up to their own timeouts.
        let mut resolved_services = match self.verify_services_up(ctx, &required_services) {
            Ok(s) => s,
            Err(e) => {
                clock.lap(Phase::Startup);
                return fail_early(
                    format!("post-up verification: {e:#}"),
                    clock.phases,
                    &warnings,
                )
                .map(|(r, reused)| (interleave::explain(pg_proxy.as_ref(), r), reused));
            }
        };
        for child in &parts.managed_children {
            if let Some(svc) = resolved_services.get_mut(&child.name) {
                svc.pid = Some(child.child.id());
            }
        }

        let database_url = match ctx.database_url(&self.config) {
            Ok(u) => u,
            Err(e) => {
                clock.lap(Phase::Startup);
                return fail_early(format!("database config: {e:#}"), clock.phases, &warnings);
            }
        };

        let resolved_aws = match &self.config.aws {
            Some(aws_cfg) => match ResolvedAwsConfig::resolve(aws_cfg, ctx, &self.config.env_guard)
            {
                Ok(resolved) => Some(resolved),
                Err(e) => {
                    clock.lap(Phase::Startup);
                    return fail_early(format!("aws config: {e:#}"), clock.phases, &warnings);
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
            stand_ins: running_stand_ins.handles(),
            pg_proxy,
        };
        clock.lap(Phase::Startup);

        let mut result = runner::execute(spec, &self.config, &target, &evidence_dir);
        clock.skip();

        // Fake providers and chaos providers always go away between specs; services and
        // containers only when the environment is not being kept for the next spec.
        // State anabasis cannot put back to clean stops the environment from being kept: a
        // virtual clock a step moved, a chaos provider (its port, and the URL the service was
        // given, change per spec), and per-run containers or compose (their `setup` cannot be
        // re-run on top of a running one).
        let leaves_unresettable_state = spec.steps.iter().any(|st| matches!(st, Step::Clock(_)))
            || running_chaos.is_some()
            || !parts.containers.is_empty()
            // A call that nobody answered goes on in the service, and one that waited for another
            // may too.
            || (spec.steps.iter()).any(|s| matches!(s, Step::Send(s) if s.acts.len() > 1))
            || running_stand_ins.handles().values().any(|s| s.waiting().is_some());
        drop(running_providers);
        drop(running_stand_ins);
        drop(running_chaos);
        let keep = !leaves_unresettable_state
            && match (&mode, &result) {
                (WarmMode::Reuse(_), Ok(r)) | (WarmMode::Fresh { retain: true, .. }, Ok(r)) => {
                    r.outcome == Outcome::Pass
                }
                _ => false,
            };
        match (&mode, keep) {
            (WarmMode::Reuse(warm), true) | (WarmMode::Fresh { warm, .. }, true) => {
                warm.store(env_key, parts);
            }
            _ => {
                drop(parts);
                let _ = std::fs::remove_file(&env_file_path);
            }
        }
        clock.lap(Phase::Teardown);

        if let Ok(r) = &mut result {
            r.phases.teardown_ms += clock.phases.teardown_ms;
            r.phases.database_ms += clock.phases.database_ms;
            r.phases.startup_ms += clock.phases.startup_ms;
            if !warnings.is_empty() {
                let joined = warnings.join("; ");
                r.warning = Some(match r.warning.take() {
                    Some(prev) => format!("{prev}; {joined}"),
                    None => joined,
                });
            }
        }
        result.map(|r| (r, reused))
    }

    /// Runs `lifecycle.reset_reused`, with the database already gone: the services are still up, and
    /// what they do meanwhile must not reach the next run.
    fn empty_reused(&self, ctx: &SlotContext) -> Result<()> {
        let lifecycle = self.config.lifecycle.as_ref();
        let Some(hook) = lifecycle.and_then(|l| l.reset_reused.as_ref()) else {
            return Ok(());
        };
        self.drop_cloned_database(ctx)?;
        let none = BTreeMap::new();
        self.run_hook("reset_reused", hook, ctx, &none, &none, &none, &[])?;
        Ok(())
    }

    /// Longest total wait for a transient environment error (`lifecycle.transient_retry_s`).
    fn transient_budget(&self) -> Duration {
        self.config
            .lifecycle
            .as_ref()
            .and_then(|l| l.transient_retry_s)
            .map_or(DEFAULT_TRANSIENT_RETRY, Duration::from_secs)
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

    /// Empties service logs in place. A reused service keeps its file open, so deleting the
    /// file would leave the log steps reading a file the service no longer writes to.
    fn truncate_service_logs(&self, ctx: &SlotContext) -> Result<()> {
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
        port_wait: Duration,
        pg_proxy: Option<&Arc<PgProxy>>,
    ) -> Result<SlotManagedChild> {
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
