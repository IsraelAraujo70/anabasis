use std::collections::BTreeMap;
use std::io::Read;
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};

use crate::config::MAX_SLOTS_LIMIT;
use crate::containers;
use crate::provider;
use crate::redact;
use crate::runner;

use super::Workbench;
use super::context::SlotContext;
use super::state::SlotInstance;
use super::util::resolve_under;

impl Workbench {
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

    pub(super) fn teardown_slot_instance(&self, inst: &SlotInstance) -> Result<()> {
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
                    if provider::pid_alive(pid) == Some(true) && !provider::is_process_of(pid, &pf)
                    {
                        lines.push(format!(
                            "service '{name}': process {pid} left alone. It did not start before '{}' \
                             was written, as far as the system says, so it is not the service",
                            pf.display()
                        ));
                    } else {
                        terminate_pid(pid);
                        stopped = true;
                    }
                    let _ = std::fs::remove_file(&pf);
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

pub(super) struct Level2ServicesGuard {
    pub(super) workbench: Workbench,
    pub(super) ctx: SlotContext,
    pub(super) env_file: PathBuf,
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

pub(super) struct SlotManagedChild {
    pub(super) name: String,
    pub(super) child: Child,
    pub(super) stop_cmd: Option<String>,
    pub(super) cwd: PathBuf,
    pub(super) pid_file: Option<PathBuf>,
}

pub(super) fn stop_managed_children(children: &mut Vec<SlotManagedChild>) {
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

pub(super) fn wait_for_port_open(port: u16, timeout: Duration) -> Result<()> {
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

pub(super) fn read_pid_file(path: &Path) -> Option<u32> {
    std::fs::read_to_string(path)
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()
}

#[cfg(unix)]
pub(super) fn terminate_pid(pid: u32) {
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
pub(super) fn terminate_pid(_pid: u32) {}
