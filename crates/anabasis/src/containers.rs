//! Isolated per-run/per-slot Docker container and Compose lifecycle management.
//!
//! Safety guarantees:
//! - Every managed container is created with labels `anabasis.managed=true`,
//!   `anabasis.run=<run_id>`, `anabasis.slot=<slot>`, and `anabasis.container=<name>`.
//! - Every exposed port is bound strictly to `127.0.0.1:<host_port>:<container_port>`.
//! - [`RunningContainers`] implements `Drop` and removes **only** the exact container IDs
//!   (or isolated Compose project) created by that execution — never touching external
//!   containers or shared Compose stacks.
//! - `anabasis down` removes only containers carrying `anabasis.managed=true` (and optional
//!   `anabasis.slot=<N>`).

use std::collections::BTreeMap;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use sha2::Digest;

use crate::config::{ComposeConfig, ContainerConfig, ContainerScope, HookSpec, ProjectConfig};
use crate::env_guard;
use crate::lifecycle::{SlotContext, run_command_with_timeout};
use crate::provider;
use crate::redact;
use crate::runner;

pub const LABEL_MANAGED: &str = "anabasis.managed";
pub const LABEL_RUN: &str = "anabasis.run";
pub const LABEL_SLOT: &str = "anabasis.slot";
pub const LABEL_CONTAINER: &str = "anabasis.container";

const DEFAULT_CONTAINER_TCP_TIMEOUT: Duration = Duration::from_secs(30);
const SETUP_OUTPUT_CAP: usize = 4_000;

static UUID_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Generates a random RFC 4122 UUID v4 string without any external RNG crate.
///
/// Reads `/dev/urandom` on Unix and falls back to mixing OS-seeded `RandomState`,
/// high-resolution clock, process ID, and an atomic counter through SHA-256 on all
/// platforms.
pub fn random_uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    let mut filled = false;
    #[cfg(unix)]
    {
        use std::io::Read;
        if std::fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut bytes))
            .is_ok()
        {
            filled = true;
        }
    }
    if !filled {
        let counter = UUID_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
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
        bytes.copy_from_slice(&digest[..16]);
    }
    // Set RFC 4122 version 4 and variant 10xx bits.
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;

    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    )
}

/// Generates a compact, Docker-safe unique run identifier (`anabasis-<12hex>`).
pub fn generate_run_id() -> String {
    let uuid = random_uuid_v4();
    let compact: String = uuid.chars().filter(|c| *c != '-').collect();
    let short = compact.get(..12).unwrap_or(&compact);
    format!("run-{short}")
}

/// Pure launch specification built for `docker run`, exposed for unit testing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerLaunchPlan {
    pub name: String,
    pub container_name: String,
    pub args: Vec<String>,
    pub primary_port: Option<u16>,
    pub extra_ports: BTreeMap<String, u16>,
}

/// Builds the exact `docker` CLI argument vector for launching one isolated container.
///
/// All ports are shifted by `port_offset` and bound strictly to `127.0.0.1`.
pub fn build_docker_run_args(
    name: &str,
    cfg: &ContainerConfig,
    slot: u8,
    run_id: &str,
    port_offset: u16,
    rendered_env: &BTreeMap<String, String>,
) -> Result<ContainerLaunchPlan> {
    let container_name = sanitize_container_name(&format!("anabasis-s{slot}-{name}-{run_id}"));
    let mut args = vec![
        "run".to_string(),
        "-d".to_string(),
        format!("--pull={}", cfg.pull.as_docker_arg()),
        "--name".to_string(),
        container_name.clone(),
        "--label".to_string(),
        format!("{LABEL_MANAGED}=true"),
        "--label".to_string(),
        format!("{LABEL_RUN}={run_id}"),
        "--label".to_string(),
        format!("{LABEL_SLOT}={slot}"),
        "--label".to_string(),
        format!("{LABEL_CONTAINER}={name}"),
    ];

    let mut primary_port = None;
    if let Some(base_port) = cfg.port {
        let host_port = base_port.checked_add(port_offset).ok_or_else(|| {
            anyhow!("container '{name}': port {base_port} + offset {port_offset} overflows u16")
        })?;
        let target_port = cfg.container_port.unwrap_or(base_port);
        args.push("-p".to_string());
        args.push(format!("127.0.0.1:{host_port}:{target_port}"));
        primary_port = Some(host_port);
    }

    let mut extra_ports = BTreeMap::new();
    for (pname, pmap) in &cfg.ports {
        let host_port = pmap.port.checked_add(port_offset).ok_or_else(|| {
            anyhow!(
                "container '{name}': ports.{pname} {} + offset {port_offset} overflows u16",
                pmap.port
            )
        })?;
        let target_port = pmap.container_port.unwrap_or(pmap.port);
        args.push("-p".to_string());
        args.push(format!("127.0.0.1:{host_port}:{target_port}"));
        extra_ports.insert(pname.clone(), host_port);
    }

    for (k, v) in rendered_env {
        args.push("-e".to_string());
        args.push(format!("{k}={v}"));
    }

    args.push(cfg.image.clone());

    Ok(ContainerLaunchPlan {
        name: name.to_string(),
        container_name,
        args,
        primary_port,
        extra_ports,
    })
}

/// Builds the isolated Docker Compose project name for a slot and run.
pub fn build_compose_project_name(compose: &ComposeConfig, slot: u8, run_id: &str) -> String {
    let prefix = compose.project_prefix.as_deref().unwrap_or("anabasis");
    sanitize_container_name(&format!("{prefix}-s{slot}-{run_id}"))
}

/// Builds `docker compose ... up -d` arguments for an isolated Compose run.
pub fn build_compose_up_args(
    compose: &ComposeConfig,
    file_path: &Path,
    project: &str,
) -> Vec<String> {
    let mut args = vec![
        "compose".to_string(),
        "-f".to_string(),
        file_path.display().to_string(),
        "-p".to_string(),
        project.to_string(),
        "up".to_string(),
        "-d".to_string(),
    ];
    args.extend(compose.services.iter().cloned());
    args
}

/// Builds `docker compose ... down` arguments for an isolated Compose run.
pub fn build_compose_down_args(
    compose: &ComposeConfig,
    file_path: &Path,
    project: &str,
) -> Vec<String> {
    let mut args = vec![
        "compose".to_string(),
        "-f".to_string(),
        file_path.display().to_string(),
        "-p".to_string(),
        project.to_string(),
        "down".to_string(),
        "--remove-orphans".to_string(),
    ];
    if compose.down_volumes {
        args.push("-v".to_string());
    }
    args
}

fn sanitize_container_name(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect()
}

#[derive(Debug)]
struct ActiveCompose {
    compose: ComposeConfig,
    file_path: PathBuf,
    project: String,
    cwd: PathBuf,
}

#[derive(Debug, Clone)]
struct StartedContainer {
    name: String,
    id: String,
    primary_port: Option<u16>,
}

/// Returns `true` if any configured container uses `scope: suite`.
pub fn has_suite_scoped_containers(config: &ProjectConfig) -> bool {
    config
        .containers
        .values()
        .any(|c| c.scope == ContainerScope::Suite)
}

/// RAII guard owning only the Docker containers and/or isolated Compose project started
/// by a single execution (or suite worker).
///
/// Dropping this guard force-removes only `containers` created in this run/worker (and tears
/// down only this run's isolated Compose project), never touching any external container.
#[derive(Debug)]
pub struct RunningContainers {
    containers: Vec<StartedContainer>,
    compose: Option<ActiveCompose>,
}

impl RunningContainers {
    pub fn empty() -> Self {
        Self {
            containers: Vec::new(),
            compose: None,
        }
    }

    /// `true` when this guard owns no container and no compose stack.
    pub fn is_empty(&self) -> bool {
        self.containers.is_empty() && self.compose.is_none()
    }

    pub fn container_ids(&self) -> Vec<String> {
        self.containers.iter().map(|c| c.id.clone()).collect()
    }

    /// Returns the running container ID for `name` if owned by this guard.
    pub fn container_id(&self, name: &str) -> Option<&str> {
        self.containers
            .iter()
            .find(|c| c.name == name)
            .map(|c| c.id.as_str())
    }

    /// Starts only `scope: suite` containers once per suite worker/slot, waiting for
    /// readiness (HTTP healthcheck or loopback TCP) without running per-spec `setup`
    /// hooks yet. Each spec execution subsequently verifies health and runs `setup`
    /// with its own fresh `{{random_uuid}}` via [`Self::start_for_run`].
    pub fn start_suite_containers(config: &ProjectConfig, ctx: &SlotContext) -> Result<Self> {
        let mut guard = Self::empty();
        if !has_suite_scoped_containers(config) {
            return Ok(guard);
        }

        let empty = BTreeMap::new();
        for (name, ccfg) in &config.containers {
            if ccfg.scope != ContainerScope::Suite {
                continue;
            }
            let rendered_env = render_container_env(name, ccfg, ctx, &empty)?;
            let started = launch_and_wait_container(name, ccfg, ctx, &rendered_env)?;
            guard.containers.push(started);
        }

        Ok(guard)
    }

    /// Starts configured `compose` (if any) and every declared container in `config.containers`,
    /// waits for readiness (HTTP healthcheck or loopback TCP), and runs any container `setup`
    /// hooks. Any failure mid-startup drops the partially populated guard and cleans up all
    /// containers already started.
    pub fn start_all(config: &ProjectConfig, ctx: &SlotContext, config_dir: &Path) -> Result<Self> {
        Self::start_for_run(config, ctx, config_dir, None)
    }

    /// Starts per-run containers (and `compose`), reusing any already-started `scope: suite`
    /// containers provided in `reused_suite`. Reused containers are health-checked and their
    /// `setup` hooks are re-executed with this run's fresh `SlotContext` (`{{random_uuid}}`).
    pub fn start_for_run(
        config: &ProjectConfig,
        ctx: &SlotContext,
        config_dir: &Path,
        reused_suite: Option<&RunningContainers>,
    ) -> Result<Self> {
        let mut guard = Self::empty();
        if config.compose.is_none() && config.containers.is_empty() {
            return Ok(guard);
        }

        let base_dir = if ctx.worktree.is_dir() {
            ctx.worktree.as_path()
        } else {
            config_dir
        };

        // 1. Optional isolated Docker Compose stack.
        if let Some(compose) = &config.compose {
            let file_path = resolve_file(base_dir, config_dir, &compose.file);
            if !file_path.is_file() {
                bail!("compose.file '{}' does not exist", file_path.display());
            }
            let project = build_compose_project_name(compose, ctx.slot, &ctx.run_id);
            let up_args = build_compose_up_args(compose, &file_path, &project);
            // Arm Compose teardown BEFORE running `up` so partial starts are always cleaned up.
            guard.compose = Some(ActiveCompose {
                compose: compose.clone(),
                file_path: file_path.clone(),
                project: project.clone(),
                cwd: base_dir.to_path_buf(),
            });

            let slot_env = ctx.render_slot_env(config)?;
            let mut cmd = Command::new("docker");
            cmd.args(&up_args)
                .current_dir(base_dir)
                .envs(&slot_env)
                .env("ANABASIS_SLOT", ctx.slot.to_string())
                .env("ANABASIS_RUN_ID", &ctx.run_id)
                .env("ANABASIS_RANDOM_UUID", &ctx.random_uuid)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let out = cmd
                .output()
                .context("failed to execute 'docker compose up' (is Docker installed?)")?;
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr);
                bail!(
                    "docker compose up failed ({}): {}",
                    out.status,
                    redact::text(&redact::marked(stderr.trim(), SETUP_OUTPUT_CAP), &[])
                );
            }
        }

        // 2. Managed per-container `docker run` instances (or reused `scope: suite` instances).
        let empty = BTreeMap::new();
        for (name, ccfg) in &config.containers {
            let rendered_env = render_container_env(name, ccfg, ctx, &empty)?;

            if ccfg.scope == ContainerScope::Suite
                && let Some(reused) = reused_suite
                && let Some(existing) = reused.containers.iter().find(|c| c.name == *name)
            {
                verify_reused_container_healthy(existing, ccfg)?;
                if let Some(setup_hook) = &ccfg.setup {
                    run_container_setup(name, setup_hook, config, ctx, base_dir, &rendered_env)?;
                }
                continue;
            }

            let started = launch_and_wait_container(name, ccfg, ctx, &rendered_env)?;
            // Record immediately so Drop always removes this container if setup fails.
            guard.containers.push(started);

            if let Some(setup_hook) = &ccfg.setup {
                run_container_setup(name, setup_hook, config, ctx, base_dir, &rendered_env)?;
            }
        }

        Ok(guard)
    }
}

fn render_container_env(
    name: &str,
    ccfg: &ContainerConfig,
    ctx: &SlotContext,
    empty: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    let mut rendered_env = BTreeMap::new();
    for (ek, ev) in &ccfg.env {
        let rendered = ctx
            .render_template(ev, "", empty)
            .with_context(|| format!("containers.{name}.env.{ek}"))?;
        rendered_env.insert(ek.clone(), rendered);
    }
    Ok(rendered_env)
}

fn launch_and_wait_container(
    name: &str,
    ccfg: &ContainerConfig,
    ctx: &SlotContext,
    rendered_env: &BTreeMap<String, String>,
) -> Result<StartedContainer> {
    let plan = build_docker_run_args(name, ccfg, ctx.slot, &ctx.run_id, ctx.offset, rendered_env)?;

    if let Some(p) = plan.primary_port
        && provider::is_port_busy(p)
    {
        bail!("container '{name}' loopback port 127.0.0.1:{p} is already in use before start");
    }
    for (pname, &p) in &plan.extra_ports {
        if provider::is_port_busy(p) {
            bail!(
                "container '{name}' loopback port '{pname}' (127.0.0.1:{p}) is already in use before start"
            );
        }
    }

    let out = Command::new("docker")
        .args(&plan.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .with_context(|| {
            format!("failed to execute 'docker run' for container '{name}' (is Docker installed?)")
        })?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!(
            "container '{name}' docker run failed ({}): {}",
            out.status,
            redact::text(&redact::marked(stderr.trim(), SETUP_OUTPUT_CAP), &[])
        );
    }

    let container_id = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if container_id.is_empty() {
        bail!("container '{name}': docker run succeeded but returned empty container ID");
    }

    let started = StartedContainer {
        name: name.to_string(),
        id: container_id.clone(),
        primary_port: plan.primary_port,
    };

    // Ensure container is cleaned up immediately if readiness wait fails before ownership transfers.
    let wait_res = wait_container_ready(name, ccfg, plan.primary_port);
    if let Err(err) = wait_res {
        let _ = Command::new("docker")
            .args(["rm", "-f", &container_id])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        return Err(err);
    }

    Ok(started)
}

fn wait_container_ready(
    name: &str,
    ccfg: &ContainerConfig,
    primary_port: Option<u16>,
) -> Result<()> {
    if let Some(hc) = &ccfg.healthcheck {
        let port = primary_port.ok_or_else(|| {
            anyhow!("container '{name}': healthcheck requires port to be configured")
        })?;
        let base_url = format!("http://127.0.0.1:{port}");
        runner::wait_for_healthcheck(&base_url, hc, None)
            .with_context(|| format!("container '{name}' healthcheck"))?;
    } else if ccfg.tcp_ready
        && let Some(port) = primary_port
    {
        wait_for_loopback_tcp(port, DEFAULT_CONTAINER_TCP_TIMEOUT)
            .with_context(|| format!("container '{name}' TCP readiness"))?;
    }
    Ok(())
}

fn verify_reused_container_healthy(
    started: &StartedContainer,
    ccfg: &ContainerConfig,
) -> Result<()> {
    if ccfg.healthcheck.is_some() || (ccfg.tcp_ready && started.primary_port.is_some()) {
        return wait_container_ready(&started.name, ccfg, started.primary_port)
            .with_context(|| format!("reused suite container '{}' is unhealthy", started.name));
    }
    let out = Command::new("docker")
        .args(["inspect", "-f", "{{.State.Running}}", &started.id])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .with_context(|| {
            format!(
                "failed to inspect reused suite container '{}'",
                started.name
            )
        })?;
    if !out.status.success() || String::from_utf8_lossy(&out.stdout).trim() != "true" {
        bail!(
            "reused suite container '{}' ({}) is not running",
            started.name,
            started.id
        );
    }
    Ok(())
}

impl Drop for RunningContainers {
    fn drop(&mut self) {
        for container in self.containers.iter().rev() {
            let id = &container.id;
            let status = Command::new("docker")
                .args(["rm", "-f", id])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .output();
            if let Ok(out) = status
                && !out.status.success()
            {
                let stderr = String::from_utf8_lossy(&out.stderr);
                eprintln!(
                    "anabasis: failed to remove managed container {id}: {}",
                    stderr.trim()
                );
            }
        }
        self.containers.clear();

        if let Some(active) = self.compose.take() {
            let down_args =
                build_compose_down_args(&active.compose, &active.file_path, &active.project);
            let _ = Command::new("docker")
                .args(&down_args)
                .current_dir(&active.cwd)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

fn build_container_setup_command(
    command_str: &str,
    cwd: &Path,
    config: &ProjectConfig,
    ctx: &SlotContext,
    container_env: &BTreeMap<String, String>,
    hook_env: &BTreeMap<String, String>,
) -> Command {
    let dead_proxy = env_guard::dead_proxy_env(&config.env_guard);
    let mut cmd = runner::build_shell_command(command_str, true);
    cmd.current_dir(cwd).env_clear();

    // Inherit only minimal OS environment (same baseline as `Step::Exec`) so parent
    // credentials such as `AWS_PROFILE` / `AWS_SESSION_TOKEN` never leak into setup hooks.
    for key in crate::spec::default_exec_inherit_env() {
        if let Ok(val) = std::env::var(&key) {
            cmd.env(key, val);
        }
    }
    #[cfg(windows)]
    for win_key in ["SystemRoot", "COMSPEC"] {
        if let Ok(val) = std::env::var(win_key) {
            cmd.env(win_key, val);
        }
    }

    cmd.envs(container_env)
        .env("ANABASIS_SLOT", ctx.slot.to_string())
        .env("ANABASIS_RUN_ID", &ctx.run_id)
        .env("ANABASIS_RANDOM_UUID", &ctx.random_uuid)
        .envs(hook_env)
        .envs(&dead_proxy)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn run_container_setup(
    name: &str,
    hook: &HookSpec,
    config: &ProjectConfig,
    ctx: &SlotContext,
    base_dir: &Path,
    container_env: &BTreeMap<String, String>,
) -> Result<()> {
    let empty = BTreeMap::new();
    let command_str = ctx
        .render_template(hook.command(), "", &empty)
        .with_context(|| format!("containers.{name}.setup command template"))?;

    let (cwd, timeout, hook_env) = match hook {
        HookSpec::Command(_) => (base_dir.to_path_buf(), None, BTreeMap::new()),
        HookSpec::Detailed(d) => {
            let cwd = match &d.cwd {
                Some(raw) => {
                    let rendered = ctx
                        .render_template(raw, "", &empty)
                        .with_context(|| format!("containers.{name}.setup.cwd template"))?;
                    let p = Path::new(&rendered);
                    if p.is_absolute() {
                        p.to_path_buf()
                    } else {
                        base_dir.join(p)
                    }
                }
                None => base_dir.to_path_buf(),
            };
            let mut rendered_env = BTreeMap::new();
            for (k, v) in &d.env {
                let val = ctx
                    .render_template(v, "", &empty)
                    .with_context(|| format!("containers.{name}.setup.env.{k} template"))?;
                rendered_env.insert(k.clone(), val);
            }
            (cwd, d.timeout_s.map(Duration::from_secs), rendered_env)
        }
    };

    let cmd =
        build_container_setup_command(&command_str, &cwd, config, ctx, container_env, &hook_env);

    let output = run_command_with_timeout(cmd, timeout)
        .with_context(|| format!("failed to run containers.{name}.setup"))?;
    if !output.status.success() {
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let redacted = redact::text(&redact::marked(combined.trim(), SETUP_OUTPUT_CAP), &[]);
        bail!(
            "containers.{name}.setup exited with {}: {redacted}",
            output.status
        );
    }
    Ok(())
}

/// Removes only Docker containers carrying `anabasis.managed=true` (and optionally
/// `anabasis.slot=<slot>`). Never touches unmanaged containers.
pub fn remove_managed_containers(slot: Option<u8>) -> Result<Vec<String>> {
    let mut ps_args = vec![
        "ps".to_string(),
        "-aq".to_string(),
        "--filter".to_string(),
        format!("label={LABEL_MANAGED}=true"),
    ];
    if let Some(s) = slot {
        ps_args.push("--filter".to_string());
        ps_args.push(format!("label={LABEL_SLOT}={s}"));
    }

    let out = Command::new("docker")
        .args(&ps_args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .context("failed to execute 'docker ps' while cleaning up managed containers")?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!(
            "docker ps failed ({}): {}",
            out.status,
            redact::text(&redact::marked(stderr.trim(), SETUP_OUTPUT_CAP), &[])
        );
    }

    let ids: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();

    let mut removed = Vec::new();
    for id in ids {
        let rm = Command::new("docker")
            .args(["rm", "-f", &id])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .with_context(|| format!("failed to execute 'docker rm -f {id}'"))?;
        if !rm.status.success() {
            let stderr = String::from_utf8_lossy(&rm.stderr);
            bail!("docker rm -f {id} failed: {}", stderr.trim());
        }
        removed.push(id);
    }
    Ok(removed)
}

/// Read-only check used by `anabasis doctor`: verifies Docker daemon is reachable and returns
/// the server version string.
pub fn check_docker_daemon() -> Result<String> {
    let out = Command::new("docker")
        .args(["version", "--format", "{{.Server.Version}}"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .context("docker executable not found or failed to launch")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("docker daemon unavailable: {}", stderr.trim());
    }
    let version = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if version.is_empty() {
        bail!("docker daemon returned empty server version");
    }
    Ok(version)
}

/// Read-only check used by `anabasis doctor`: returns `true` if `image` is present locally.
pub fn check_docker_image_present(image: &str) -> Result<bool> {
    let out = Command::new("docker")
        .args(["image", "inspect", "--format", "{{.Id}}", image])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("failed to execute 'docker image inspect'")?;
    Ok(out.success())
}

/// Read-only check used by `anabasis doctor`: verifies `docker compose version` succeeds.
pub fn check_docker_compose() -> Result<String> {
    let out = Command::new("docker")
        .args(["compose", "version", "--short"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .context("failed to execute 'docker compose version'")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("docker compose unavailable: {}", stderr.trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn resolve_file(primary: &Path, fallback: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        return p.to_path_buf();
    }
    let candidate = primary.join(p);
    if candidate.exists() {
        candidate
    } else {
        fallback.join(p)
    }
}

fn wait_for_loopback_tcp(port: u16, timeout: Duration) -> Result<()> {
    let start = Instant::now();
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    loop {
        if TcpStream::connect_timeout(&addr, Duration::from_millis(150)).is_ok() {
            return Ok(());
        }
        if start.elapsed() >= timeout {
            bail!(
                "container did not listen on 127.0.0.1:{port} within {}s",
                timeout.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ContainerPortMap, ProjectConfig, PullPolicy};

    #[test]
    fn random_uuid_v4_matches_rfc4122_and_is_unique() {
        let a = random_uuid_v4();
        let b = random_uuid_v4();
        assert_ne!(a, b);
        assert_eq!(a.len(), 36);
        let parts: Vec<&str> = a.split('-').collect();
        assert_eq!(parts.len(), 5);
        assert_eq!(parts[0].len(), 8);
        assert_eq!(parts[1].len(), 4);
        assert_eq!(parts[2].len(), 4);
        assert_eq!(parts[3].len(), 4);
        assert_eq!(parts[4].len(), 12);
        assert!(parts[2].starts_with('4'), "expected v4 UUID: {a}");
        let variant_nibble = parts[3].chars().next().unwrap();
        assert!(
            matches!(variant_nibble, '8' | '9' | 'a' | 'b'),
            "expected RFC 4122 variant nibble in {a}"
        );
    }

    #[test]
    fn builds_docker_run_args_with_labels_pull_never_loopback_ports_and_env() {
        let mut extra = BTreeMap::new();
        extra.insert(
            "metrics".to_string(),
            ContainerPortMap {
                port: 4510,
                container_port: Some(9090),
            },
        );
        let cfg = ContainerConfig {
            image: "localstack/localstack:3.8.1".to_string(),
            port: Some(4566),
            container_port: Some(4566),
            ports: extra,
            env: BTreeMap::new(),
            pull: PullPolicy::Never,
            scope: ContainerScope::Run,
            healthcheck: None,
            tcp_ready: true,
            setup: None,
        };
        let rendered_env = BTreeMap::from([
            ("SERVICES".to_string(), "dynamodb,sqs".to_string()),
            ("TABLE_PREFIX".to_string(), "t-abc".to_string()),
        ]);

        let plan = build_docker_run_args(
            "localstack",
            &cfg,
            2,
            "run-1234567890ab",
            2200,
            &rendered_env,
        )
        .unwrap();
        assert_eq!(plan.primary_port, Some(6766));
        assert_eq!(plan.extra_ports.get("metrics"), Some(&6710));
        assert_eq!(plan.args[0], "run");
        assert_eq!(plan.args[1], "-d");
        assert!(plan.args.contains(&"--pull=never".to_string()));
        assert!(plan.args.contains(&"anabasis.managed=true".to_string()));
        assert!(
            plan.args
                .contains(&"anabasis.run=run-1234567890ab".to_string())
        );
        assert!(plan.args.contains(&"anabasis.slot=2".to_string()));
        assert!(
            plan.args
                .contains(&"anabasis.container=localstack".to_string())
        );
        assert!(plan.args.contains(&"127.0.0.1:6766:4566".to_string()));
        assert!(plan.args.contains(&"127.0.0.1:6710:9090".to_string()));
        assert!(plan.args.contains(&"SERVICES=dynamodb,sqs".to_string()));
        assert!(plan.args.contains(&"TABLE_PREFIX=t-abc".to_string()));
        assert_eq!(plan.args.last().unwrap(), "localstack/localstack:3.8.1");
    }

    #[test]
    fn config_allows_empty_services_when_containers_or_compose_present() {
        let yaml_containers = r#"
version: 2
containers:
  localstack:
    image: localstack/localstack:3.8.1
    port: 4566
    pull: never
    env:
      SERVICES: "dynamodb,sqs"
      RUN_TOKEN: "{{random_uuid}}"
aws:
  endpoint: "{{containers.localstack.url}}"
  region: us-east-1
  table_prefix: "test-{{random_uuid}}-"
"#;
        let cfg = ProjectConfig::parse_str(yaml_containers).unwrap();
        assert!(cfg.services.is_empty());
        assert_eq!(cfg.containers.len(), 1);
        assert_eq!(cfg.containers["localstack"].pull, PullPolicy::Never);

        let yaml_compose = r#"
version: 2
compose:
  file: docker-compose.test.yml
  services: [localstack]
  project_prefix: insiderxl
"#;
        let cfg_compose = ProjectConfig::parse_str(yaml_compose).unwrap();
        assert!(cfg_compose.services.is_empty());
        assert!(cfg_compose.compose.is_some());

        // Still rejects empty services when neither containers nor compose is set.
        assert!(ProjectConfig::parse_str("version: 2\nservices: {}\n").is_err());

        // Still rejects duplicate ports across containers and services.
        let dup_port = r#"
version: 2
services:
  api: { port: 4566, start: "node a.js" }
containers:
  localstack: { image: "localstack/localstack:3.8.1", port: 4566 }
"#;
        assert!(ProjectConfig::parse_str(dup_port).is_err());
    }

    #[test]
    fn slot_context_renders_container_and_uuid_templates() {
        let cfg = ProjectConfig::parse_str(
            r#"
version: 2
containers:
  localstack:
    image: localstack/localstack:3.8.1
    port: 4566
    ports:
      edge: { port: 4567 }
slots:
  default: 2
  max: 4
  port_offset: { base: 2000, step: 100 }
"#,
        )
        .unwrap();
        let ctx = SlotContext::new(
            &cfg,
            1,
            "abc1234",
            PathBuf::from(".anabasis"),
            PathBuf::from("."),
        )
        .unwrap();
        let empty = BTreeMap::new();
        assert_eq!(
            ctx.render_template("{{containers.localstack.port}}", "", &empty)
                .unwrap(),
            "6666"
        );
        assert_eq!(
            ctx.render_template("{{containers.localstack.url}}", "", &empty)
                .unwrap(),
            "http://127.0.0.1:6666"
        );
        assert_eq!(
            ctx.render_template("{{containers.localstack.ports.edge}}", "", &empty)
                .unwrap(),
            "6667"
        );
        let uuid = ctx.render_template("{{random_uuid}}", "", &empty).unwrap();
        assert_eq!(uuid, ctx.random_uuid);
        assert_eq!(uuid.len(), 36);
        let run_id = ctx.render_template("{{run_id}}", "", &empty).unwrap();
        assert_eq!(run_id, ctx.run_id);
        assert!(run_id.starts_with("run-"));
    }

    #[test]
    fn compose_args_isolate_project_name_and_respect_down_volumes() {
        let compose = ComposeConfig {
            file: "docker-compose.test.yml".to_string(),
            services: vec!["localstack".to_string(), "redis".to_string()],
            project_prefix: Some("insiderxl".to_string()),
            down_volumes: true,
        };
        let project = build_compose_project_name(&compose, 3, "run-abc123");
        assert_eq!(project, "insiderxl-s3-run-abc123");

        let file = Path::new("/tmp/docker-compose.test.yml");
        let up = build_compose_up_args(&compose, file, &project);
        assert_eq!(
            up,
            vec![
                "compose",
                "-f",
                "/tmp/docker-compose.test.yml",
                "-p",
                "insiderxl-s3-run-abc123",
                "up",
                "-d",
                "localstack",
                "redis"
            ]
        );
        let down = build_compose_down_args(&compose, file, &project);
        assert_eq!(
            down,
            vec![
                "compose",
                "-f",
                "/tmp/docker-compose.test.yml",
                "-p",
                "insiderxl-s3-run-abc123",
                "down",
                "--remove-orphans",
                "-v"
            ]
        );
    }

    #[test]
    fn parses_container_scope_default_run_and_suite_and_rejects_invalid() {
        let cfg = ProjectConfig::parse_str(
            r#"
version: 2
containers:
  ephemeral:
    image: localstack/localstack:3.8.1
    port: 4566
  shared:
    image: localstack/localstack:3.8.1
    port: 4567
    scope: suite
"#,
        )
        .unwrap();
        assert_eq!(cfg.containers["ephemeral"].scope, ContainerScope::Run);
        assert_eq!(cfg.containers["shared"].scope, ContainerScope::Suite);
        assert!(has_suite_scoped_containers(&cfg));

        let run_only = ProjectConfig::parse_str(
            r#"
version: 2
containers:
  ephemeral:
    image: localstack/localstack:3.8.1
    port: 4566
"#,
        )
        .unwrap();
        assert!(!has_suite_scoped_containers(&run_only));

        assert!(
            ProjectConfig::parse_str(
                r#"
version: 2
containers:
  bad:
    image: localstack/localstack:3.8.1
    scope: global
"#
            )
            .is_err()
        );
    }

    #[test]
    fn container_setup_uses_env_clear_and_blocks_parent_env_leakage() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let cfg = ProjectConfig::parse_str(
            r#"
version: 2
containers:
  localstack:
    image: localstack/localstack:3.8.1
    port: 4566
    env:
      CONTAINER_ONLY: "from-container"
env_guard:
  dead_proxy: http://127.0.0.1:9
"#,
        )
        .unwrap();
        let ctx = SlotContext::new(&cfg, 0, "", root.join(".anabasis"), root.clone()).unwrap();
        let container_env = BTreeMap::from([("CONTAINER_ONLY".into(), "from-container".into())]);
        let hook_env = BTreeMap::from([("SETUP_ONLY".into(), "from-setup".into())]);

        let cmd =
            build_container_setup_command("echo ok", &root, &cfg, &ctx, &container_env, &hook_env);
        let envs: BTreeMap<String, Option<String>> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|val| val.to_string_lossy().into_owned()),
                )
            })
            .collect();

        // Cargo always sets CARGO_PKG_NAME in test processes; env_clear() must not inherit it.
        assert!(std::env::var("CARGO_PKG_NAME").is_ok());
        assert!(!envs.contains_key("CARGO_PKG_NAME"));
        assert!(!envs.contains_key("AWS_PROFILE"));
        assert!(!envs.contains_key("AWS_SESSION_TOKEN"));

        // Minimal inherited env + container.env + setup.env + slot metadata + dead_proxy exist.
        assert!(envs.contains_key("PATH"));
        assert_eq!(
            envs.get("CONTAINER_ONLY").and_then(|v| v.as_deref()),
            Some("from-container")
        );
        assert_eq!(
            envs.get("SETUP_ONLY").and_then(|v| v.as_deref()),
            Some("from-setup")
        );
        assert_eq!(
            envs.get("ANABASIS_RANDOM_UUID").and_then(|v| v.as_deref()),
            Some(ctx.random_uuid.as_str())
        );
        assert_eq!(
            envs.get("HTTP_PROXY").and_then(|v| v.as_deref()),
            Some("http://127.0.0.1:9")
        );

        // Also execute a real setup hook and verify the child process does not see CARGO_PKG_NAME.
        let dump_file = root.join("setup-env.txt");
        let dump_path = dump_file.to_string_lossy().replace('\\', "/");
        #[cfg(unix)]
        let script = format!(
            "printf 'CARGO=%s|CONT=%s|SETUP=%s|UUID=%s|PROXY=%s\\n' \"${{CARGO_PKG_NAME:-}}\" \"$CONTAINER_ONLY\" \"$SETUP_ONLY\" \"$ANABASIS_RANDOM_UUID\" \"$HTTP_PROXY\" > \"{dump_path}\""
        );
        #[cfg(windows)]
        let script = format!(
            "echo CARGO=%CARGO_PKG_NAME%^|CONT=%CONTAINER_ONLY%^|SETUP=%SETUP_ONLY%^|UUID=%ANABASIS_RANDOM_UUID%^|PROXY=%HTTP_PROXY%> \"{dump_path}\""
        );
        let hook = HookSpec::Detailed(crate::config::HookDetail {
            command: script,
            cwd: None,
            timeout_s: Some(15),
            env: hook_env,
        });
        run_container_setup("localstack", &hook, &cfg, &ctx, &root, &container_env).unwrap();

        let dumped = std::fs::read_to_string(&dump_file).unwrap();
        assert!(
            dumped.contains("CARGO=|"),
            "parent CARGO_PKG_NAME leaked into setup hook: {dumped}"
        );
        assert!(dumped.contains("CONT=from-container"), "{dumped}");
        assert!(dumped.contains("SETUP=from-setup"), "{dumped}");
        assert!(
            dumped.contains(&format!("UUID={}", ctx.random_uuid)),
            "{dumped}"
        );
        assert!(dumped.contains("PROXY=http://127.0.0.1:9"), "{dumped}");
    }
}
