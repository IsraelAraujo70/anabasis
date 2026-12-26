use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::env_guard::{self, EnvOrigin};
use crate::json_match::{check_with, extract_saves};
use crate::lifecycle::{resolve_under, run_command_with_timeout};
use crate::redact::{MAX_SHOWN, marked};
use crate::spec::{ExecJsonSource, ExecStep};

use super::level1::build_shell_command;
use super::template::{interpolate_conditions_runtime, interpolate_runtime};
use super::{ExecCtx, MAX_RESPONSE_BYTES, StepOutcome, describe_ok};

// -----------------------------------------------------------------------------
// Exec step (isolated env_clear + dead_proxy + optional JSON parsing)
// -----------------------------------------------------------------------------

pub(super) fn build_isolated_exec_command(
    command: &str,
    args: &[String],
    cwd: &Path,
    inherit_env: &[String],
    extra_env: &BTreeMap<String, String>,
    env_guard_cfg: &crate::config::EnvGuardConfig,
) -> Command {
    if !args.is_empty() {
        return build_isolated_program(command, args, cwd, inherit_env, extra_env, env_guard_cfg);
    }
    let cmd = build_shell_command(command, false);
    isolate(cmd, true, cwd, inherit_env, extra_env, env_guard_cfg)
}

/// The same for a program and its arguments, which no shell reads, also when there are none.
pub(super) fn build_isolated_program(
    program: &str,
    args: &[String],
    cwd: &Path,
    inherit_env: &[String],
    extra_env: &BTreeMap<String, String>,
    env_guard_cfg: &crate::config::EnvGuardConfig,
) -> Command {
    let mut cmd = Command::new(program);
    cmd.args(args);
    isolate(cmd, false, cwd, inherit_env, extra_env, env_guard_cfg)
}

#[cfg_attr(not(windows), allow(unused_variables))]
fn isolate(
    mut cmd: Command,
    is_shell: bool,
    cwd: &Path,
    inherit_env: &[String],
    extra_env: &BTreeMap<String, String>,
    env_guard_cfg: &crate::config::EnvGuardConfig,
) -> Command {
    cmd.current_dir(cwd).env_clear();

    for key in inherit_env {
        let lower = key.to_ascii_lowercase();
        if lower.ends_with("_proxy") || lower == "proxy" {
            continue;
        }
        if let Ok(val) = std::env::var(key) {
            cmd.env(key, val);
        }
    }

    #[cfg(windows)]
    if is_shell {
        for win_key in ["SystemRoot", "COMSPEC"] {
            if let Ok(val) = std::env::var(win_key) {
                cmd.env(win_key, val);
            }
        }
    }

    cmd.envs(extra_env);
    // Dead proxy always takes highest precedence.
    let dead_proxy = env_guard::dead_proxy_env(env_guard_cfg);
    cmd.envs(&dead_proxy);

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

pub(super) fn step_exec(ctx: &mut ExecCtx<'_>, e: &ExecStep) -> (StepOutcome, Value, Value, Value) {
    let err = |msg: String, sent: Value| (StepOutcome::Error(msg), sent, Value::Null, Value::Null);

    let command = match interpolate_runtime(&e.command, &ctx.vars, &ctx.target.runtime_templates) {
        Ok(c) if !c.trim().is_empty() => c,
        Ok(_) => {
            return err(
                "exec command is empty after interpolation".into(),
                Value::Null,
            );
        }
        Err(ex) => return err(format!("{ex:#}"), Value::Null),
    };

    let mut args = Vec::with_capacity(e.args.len());
    for raw_arg in &e.args {
        match interpolate_runtime(raw_arg, &ctx.vars, &ctx.target.runtime_templates) {
            Ok(a) => args.push(a),
            Err(ex) => return err(format!("exec arg: {ex:#}"), Value::Null),
        }
    }

    let cwd = match &e.cwd {
        Some(raw) => match interpolate_runtime(raw, &ctx.vars, &ctx.target.runtime_templates) {
            Ok(rendered) => resolve_under(&ctx.target.root_dir, &rendered),
            Err(ex) => return err(format!("exec cwd: {ex:#}"), Value::Null),
        },
        None => ctx.target.root_dir.clone(),
    };

    let mut rendered_env = BTreeMap::new();
    let mut masked_env = BTreeMap::new();
    for (k, raw_v) in &e.env {
        let val = match interpolate_runtime(raw_v, &ctx.vars, &ctx.target.runtime_templates) {
            Ok(v) => v,
            Err(ex) => return err(format!("exec env '{k}': {ex:#}"), Value::Null),
        };
        if let Err(ex) = env_guard::validate_env(EnvOrigin::Env, k, &val, &ctx.config.env_guard) {
            return err(format!("exec env '{k}': {ex:#}"), Value::Null);
        }
        if env_guard::is_credential_env(k) {
            ctx.record_secret(val.clone());
        }
        masked_env.insert(k.clone(), env_guard::display_env_value(k, &val));
        rendered_env.insert(k.clone(), val);
    }

    let sent = json!({
        "command": command,
        "args": args,
        "cwd": cwd,
        "env": masked_env,
        "inherit_env": e.inherit_env,
        "timeout_s": e.timeout_s,
        "parse_json": e.parse_json,
    });

    let mut stdout_contains = Vec::with_capacity(e.expect.stdout_contains.len());
    for raw in &e.expect.stdout_contains {
        match interpolate_runtime(raw, &ctx.vars, &ctx.target.runtime_templates) {
            Ok(s) if !s.is_empty() => stdout_contains.push(s),
            Ok(_) => {
                return err(
                    "exec expect.stdout_contains needle is empty after interpolation".into(),
                    sent,
                );
            }
            Err(ex) => return err(format!("exec expect.stdout_contains: {ex:#}"), sent),
        }
    }
    let mut stdout_not_contains = Vec::with_capacity(e.expect.stdout_not_contains.len());
    for raw in &e.expect.stdout_not_contains {
        match interpolate_runtime(raw, &ctx.vars, &ctx.target.runtime_templates) {
            Ok(s) if !s.is_empty() => stdout_not_contains.push(s),
            Ok(_) => {
                return err(
                    "exec expect.stdout_not_contains needle is empty after interpolation".into(),
                    sent,
                );
            }
            Err(ex) => return err(format!("exec expect.stdout_not_contains: {ex:#}"), sent),
        }
    }
    let json_conds = match interpolate_conditions_runtime(
        &e.expect.json,
        &ctx.vars,
        &ctx.target.runtime_templates,
    ) {
        Ok(c) => c,
        Err(ex) => return err(format!("exec expect.json: {ex:#}"), sent),
    };

    let cmd = build_isolated_exec_command(
        &command,
        &args,
        &cwd,
        &e.inherit_env,
        &rendered_env,
        &ctx.config.env_guard,
    );
    let output = match run_command_with_timeout(cmd, Some(Duration::from_secs(e.timeout_s))) {
        Ok(o) => o,
        Err(ex) => return err(format!("exec failed: {ex:#}"), sent),
    };

    let exit_code = output.status.code();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();

    let parsed_json_res: Option<Result<Value>> = match &e.parse_json {
        ExecJsonSource::None => None,
        ExecJsonSource::Stdout => Some(
            serde_json::from_str::<Value>(stdout.trim()).context("exec stdout is not valid JSON"),
        ),
        ExecJsonSource::File(raw_path) => Some((|| -> Result<Value> {
            let rel = interpolate_runtime(raw_path, &ctx.vars, &ctx.target.runtime_templates)?;
            if Path::new(&rel).is_absolute() || rel.split(['/', '\\']).any(|seg| seg == "..") {
                bail!("parse_json.file '{rel}' must be a relative path free of '..'");
            }
            let full = resolve_under(&ctx.target.root_dir, &rel);
            let meta = std::fs::metadata(&full)
                .with_context(|| format!("failed to stat parse_json file {}", full.display()))?;
            if meta.len() > MAX_RESPONSE_BYTES {
                bail!(
                    "parse_json file {} exceeds {MAX_RESPONSE_BYTES} byte cap",
                    full.display()
                );
            }
            let raw = std::fs::read_to_string(&full)
                .with_context(|| format!("failed to read parse_json file {}", full.display()))?;
            serde_json::from_str::<Value>(&raw)
                .with_context(|| format!("invalid JSON in {}", full.display()))
        })()),
    };

    let parsed_json_opt = parsed_json_res
        .as_ref()
        .and_then(|res| res.as_ref().ok())
        .cloned();

    let mut received = json!({
        "exit_code": exit_code,
        "stdout_bytes": output.stdout.len(),
        "stderr_bytes": output.stderr.len(),
        "stdout": marked(&stdout, 2_000),
        "stderr": marked(&stderr, 1_000),
    });
    if let Some(parsed) = &parsed_json_opt {
        received["json"] = parsed.clone();
    }

    let raw_output = parsed_json_opt.clone().unwrap_or_else(|| {
        json!({
            "exit_code": exit_code,
            "stdout": stdout,
        })
    });

    if let Some(expected_code) = e.expect.exit_code
        && exit_code != Some(expected_code)
    {
        return (
            StepOutcome::Mismatch(format!(
                "expected exit_code {expected_code}, got {} (stderr: {})",
                exit_code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "signal".to_string()),
                marked(stderr.trim(), MAX_SHOWN)
            )),
            sent,
            received,
            raw_output,
        );
    }

    for needle in &stdout_contains {
        if !stdout.contains(needle.as_str()) {
            return (
                StepOutcome::Mismatch(format!(
                    "stdout expected to contain {}, got {}",
                    marked(&format!("{needle:?}"), MAX_SHOWN),
                    marked(stdout.trim(), MAX_SHOWN)
                )),
                sent,
                received,
                raw_output,
            );
        }
    }

    for needle in &stdout_not_contains {
        if stdout.contains(needle.as_str()) {
            return (
                StepOutcome::Mismatch(format!(
                    "stdout expected not to contain {}",
                    marked(&format!("{needle:?}"), MAX_SHOWN)
                )),
                sent,
                received,
                raw_output,
            );
        }
    }

    if let Some(Err(parse_err)) = parsed_json_res {
        return (
            StepOutcome::Mismatch(format!("{parse_err:#}")),
            sent,
            received,
            raw_output,
        );
    }

    if let Some(parsed) = &parsed_json_opt {
        match check_with(parsed, &json_conds, false) {
            Err(ex) => {
                return (
                    StepOutcome::Error(format!("{ex:#}")),
                    sent,
                    received,
                    raw_output,
                );
            }
            Ok(Some(mismatch)) => {
                return (StepOutcome::Mismatch(mismatch), sent, received, raw_output);
            }
            Ok(None) => {}
        }
    }

    if !e.save.is_empty() {
        let save_source = parsed_json_opt
            .clone()
            .unwrap_or_else(|| Value::String(stdout.clone()));
        match extract_saves(&save_source, &e.save, &mut ctx.vars) {
            Ok(extracted) => {
                for secret in extracted.secrets {
                    ctx.record_secret(secret);
                }
            }
            Err(ex) => {
                return (
                    StepOutcome::Mismatch(format!("{ex:#}")),
                    sent,
                    received,
                    raw_output,
                );
            }
        }
    }

    let mut summary_parts = Vec::new();
    if let Some(code) = exit_code {
        summary_parts.push(format!("exit {code}"));
    }
    let cond_summary = describe_ok(None, &json_conds, false);
    if !cond_summary.is_empty() {
        summary_parts.push(cond_summary);
    }
    if !e.save.is_empty() {
        let names: Vec<&str> = e.save.keys().map(String::as_str).collect();
        summary_parts.push(format!("saved {}", names.join(", ")));
    }
    (
        StepOutcome::Match(summary_parts.join(", ")),
        sent,
        received,
        raw_output,
    )
}
