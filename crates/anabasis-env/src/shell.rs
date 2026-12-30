//! Starting a shell command and waiting for a service to answer its healthcheck.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::config::HealthcheckConfig;

/// Between two looks at a service that does not answer yet.
const NOBODY_ANSWERS: Duration = Duration::from_millis(50);

/// Waits until the service answers `hc.path` with `hc.status`. `hc.interval_ms` is between two
/// answers. Until the first one it looks more often, which no service notices: nothing of it runs.
pub fn wait_for_healthcheck(
    base_url: &str,
    hc: &HealthcheckConfig,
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
        let pause = match agent.get(&url).call() {
            Ok(resp) if resp.status() == hc.status => return Ok(()),
            Err(ureq::Error::Status(status, _)) if status == hc.status => return Ok(()),
            Err(ureq::Error::Transport(_)) => interval.min(NOBODY_ANSWERS),
            _ => interval,
        };
        if start.elapsed() >= timeout {
            bail!(
                "healthcheck {url} did not return status {} within {}s",
                hc.status,
                hc.timeout_s
            );
        }
        sleep(pause.min(timeout.saturating_sub(start.elapsed())));
    }
}

pub fn build_shell_command(command: &str, prefer_exec: bool) -> Command {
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

pub fn run_shell_command(
    command: &str,
    cwd: &Path,
    extra_env: &BTreeMap<String, String>,
) -> Result<std::process::Output> {
    let mut cmd = build_shell_command(command, false);
    cmd.current_dir(cwd).envs(extra_env).stdin(Stdio::null());
    cmd.output()
        .with_context(|| format!("failed to execute shell command '{command}'"))
}
